//! Router-side lowering of GQL `SEARCH ... IN (VECTOR INDEX ... FOR ... LIMIT ...)`
//! (ADR 0034).
//!
//! This module is the execution boundary between the provider-neutral GQL planner
//! (`PlanOp::Search`) and the Router-owned vector-index catalog / canister dispatch. It supports
//! a narrow leading `NodeScan + Search` shape, one top-level non-leading `SEARCH` after a bound
//! vertex, one to eight `AND`-connected same-binding equality `SEARCH ... WHERE` predicates on
//! distinct properties, one same-binding numeric range `SEARCH ... WHERE` predicate, exactly two
//! same-binding numeric range predicates on the same property forming one lower (`>`/`>=`) and one
//! upper (`<`/`<=`) bound, one equality arm plus one one-sided range arm on distinct properties,
//! one equality arm plus two same-property range arms on a distinct property, two to sixteen
//! `OR`-connected same-binding same-property equality predicates, two to sixteen
//! `OR`-connected same-binding pure equality predicates where property names may repeat or differ,
//! two to sixteen `OR`-connected same-binding same-property or cross-property one-sided numeric range
//! predicates, and two to sixteen `OR`-connected same-binding heterogeneous equality/range predicates
//! where each leaf is independently an equality or a one-sided numeric range comparison. All
//! unsupported shapes are rejected with explicit `InvalidArgument` errors. For a leading search it
//! dispatches the remaining graph-tail plan from row-shaped vector-search seeds. For a non-leading
//! search it attaches an explicit per-shard resolved-search relation to the normal read dispatch.

use gleaph_gql_ic_wire::{GqlWirePathElement, GqlWireValue, decode_rows_blob, encode_rows_blob};
use gleaph_graph_kernel::index::{PostingHit, PostingHitPage, PropertyPostingCursor};
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::planner_stats::RouterGraphStats;
use gleaph_graph_kernel::entry::{GraphId, PropertyId, VertexLabelId};
use gleaph_graph_kernel::federation::{EncodedVertexId, ShardId, decode_global_vertex_id};
use gleaph_graph_kernel::index::{
    IndexEqualSpec, LookupEqualPageRequest, LookupIntersectionPageForLabelRequest,
    LookupRangeIntersectionPageForLabelRequest, MAX_EQUALITY_INTERSECTION_ARMS,
    MAX_INDEX_VALUE_KEY_BYTES,
};
use gleaph_graph_kernel::plan_exec::{
    ExecutePlanArgs, GqlExecutionMode, GqlQueryResult, ResolvedSearchVertexHitWire,
    ResolvedSearchWire, SeedBindingsWire, SeedFloat64Binding, SeedRelationWire, SeedRowWire,
    SeedVertexBinding,
};
use gleaph_graph_kernel::search_expand::{
    self, ExpandCandidate, ExpandHit, ExpandHops, ExpandWeight, ExpandWeights, SearchExpandArgs,
};
use gleaph_graph_kernel::search_weights::{RerankPassages, SearchWeightsPatch, TextShare};
use gleaph_graph_kernel::vector_index::{
    MAX_VECTOR_SEARCH_FILTER_CANDIDATES, MAX_VECTOR_SEARCH_TOP_K, VectorMetric, VectorOutputShape,
    VectorSearchHit, VectorSearchRequest, VectorSubject,
};
use gleaph_routing_wire::EmbeddingModelId;
use leaph_gql::ast::ExprKind;
use leaph_gql::{Value, value_to_index_key_bytes};

use crate::query_embedding::{
    LateRerankRequest, QueryTokens, QueryVector, QueryVectorSource, RerankQuery,
};
use leaph_gql_planner::plan::{
    NodeLabelRef, PhysicalPlan, PlanOp, ProjectColumn, SearchFusion, SearchOutputKind,
    SearchOutputPlan, SearchProviderPlan, Str, TextRetrieverPlan,
};

use crate::RouterStore;
use crate::facade::stable::{index_name_catalog, indexed_catalog, vector_index_catalog};
use crate::federation::{empty_execute_plan_result, federated_read, merge_execute_plan_result};
use crate::gql_text_scan::{
    RankedText, TextHitWire, TextRanking, TextRankingRequest, ranked_text_vertices,
    resolve_named_text_index,
};
use crate::graph_client::execute_plan_on_graph;
use crate::index_client::RouterIndexClient;
use crate::state::RouterError;
use gleaph_graph_kernel::search_scoring::{
    ExpandParts, FusionWeight, LatePart, LateParts, PartsFusion, PartsVertex, Ranking, ReachedPart,
    Scored, SearchScoreParts, TextPart, TextParts, VectorPart, best_passage, mix_rerank,
    normalized_score_fusion, reciprocal_rank_fusion, score_reached, seed_scores,
};
use gleaph_graph_kernel::text_wire::MAX_SEARCH_K;

/// Execute a GQL plan whose leading ops are a supported `SEARCH` vector-search prefix.
///
/// Returns `Ok(None)` if the plan does not contain `PlanOp::Search` at all, allowing the caller
/// to fall through to the normal dispatch path. Returns `Err` for any `SEARCH` shape that is not
/// accepted by Slice 3; that description belongs to [`try_execute_gql_search`], which takes
/// [`SearchEntry`] rather than seven positional arguments.
/// What a GQL `SEARCH` execution needs: the plan, the graph, the parameter blob and the execution context.
///
/// Seven positional arguments, three of them distinct reference types and two of them (`params_blob`, `mode`) easy to transpose with
/// the caller and the store. The decoded parameter map is not a field: this entry decodes the blob itself, once.
#[derive(Clone, Copy)]
pub(crate) struct SearchEntry<'a> {
    pub(crate) plan: &'a PhysicalPlan,
    pub(crate) graph_id: GraphId,
    pub(crate) params_blob: &'a [u8],
    pub(crate) mode: GqlExecutionMode,
    pub(crate) stats: &'a RouterGraphStats,
    pub(crate) store: &'a RouterStore,
    pub(crate) caller: candid::Principal,
}

/// Test-only no-anchor entry point: production paths pass an explicit anchor resolver so
/// `$anchor.embedding` can read the stored vector from the Vector canister.
#[cfg(test)]
pub(crate) async fn try_execute_gql_search<V, Vf>(
    entry: SearchEntry<'_>,
    vector_search: V,
) -> Result<Option<GqlQueryResult>, RouterError>
where
    // FnMut because authz-aware deepening (ADR 0078) invokes the same dispatch closure
    // once per round.
    V: FnMut(candid::Principal, VectorSearchRequest) -> Vf,
    Vf: Future<Output = Result<gleaph_graph_kernel::vector_index::VectorSearchResult, RouterError>>,
{
    try_execute_gql_search_with_query_vector(
        entry,
        vector_search,
        |_| {
            std::future::ready(Err(RouterError::InvalidArgument(
                "SEARCH FOR $anchor.embedding or text requires the canister read path".into(),
            )))
        },
        |_| {
            std::future::ready(Err(RouterError::InvalidArgument(
                "hybrid SEARCH requires the text-canister read path".into(),
            )))
        },
        |_| {
            std::future::ready(Err(RouterError::InvalidArgument(
                "SEARCH ... RERANK requires the canister read path".into(),
            )))
        },
        SearchOutput::Rows,
    )
    .await
}

/// Executes a plan with a `SEARCH`, or answers `Ok(None)` when it has none. The three sources are
/// injected so tests can stand in for the canisters: `vector_search` ranks the vector index,
/// `query_vector` reads a stored anchor embedding or embeds a text `FOR`
/// ([`crate::query_embedding::query_vector`] in production), `text_ranking` ranks the TEXT
/// index of a hybrid search, and `late_rerank` scores `RERANK`'s window by late interaction
/// ([`crate::query_embedding::late_rerank`] in production).
pub(crate) async fn try_execute_gql_search_with_query_vector<V, Vf, E, Ef, T, Tf, L, Lf>(
    entry: SearchEntry<'_>,
    vector_search: V,
    mut query_vector: E,
    mut text_ranking: T,
    late_rerank: L,
    output: SearchOutput<'_>,
) -> Result<Option<GqlQueryResult>, RouterError>
where
    L: FnMut(LateRerankRequest) -> Lf,
    Lf: Future<Output = Result<Vec<Vec<f32>>, RouterError>>,
    V: FnMut(candid::Principal, VectorSearchRequest) -> Vf,
    Vf: Future<Output = Result<gleaph_graph_kernel::vector_index::VectorSearchResult, RouterError>>,
    E: FnMut(QueryVectorSource) -> Ef,
    Ef: Future<Output = Result<Option<QueryVector>, RouterError>>,
    T: FnMut(TextRankingRequest) -> Tf,
    Tf: Future<Output = Result<Vec<TextHitWire>, RouterError>>,
{
    let SearchEntry {
        plan,
        graph_id,
        params_blob,
        mode,
        stats,
        store,
        caller,
    } = entry;
    if !leaph_gql_planner::plan_contains_search(plan) {
        return Ok(None);
    }

    // Multiple independent `MATCH` parts are planned as a `CartesianProduct`; a `SEARCH` on the
    // right side is then nested and would be rejected by the top-level search classifier. A
    // cross product is a nested-loop concatenation, so flatten it before classifying: this is the
    // only way a bound-anchor source (`MATCH (anchor) MATCH (f) SEARCH f ... FOR anchor.embedding`)
    // can reach the search lowering. The flattened ops preserve the original left-to-right order.
    let flattened;
    let plan = if plan
        .ops()
        .iter()
        .any(|op| matches!(op, PlanOp::CartesianProduct { .. }))
    {
        flattened = PhysicalPlan::from_ops(flatten_cartesian_products(plan.ops().to_vec()));
        &flattened
    } else {
        plan
    };

    if mode != GqlExecutionMode::Query {
        return Err(RouterError::InvalidArgument(
            "GQL SEARCH lowering only supports query mode in this slice".into(),
        ));
    }

    let position = analyze_search_shape(plan, graph_id, store)?;
    let params = gleaph_gql_ic::wire::decode_gql_params_blob(params_blob).map_err(|e| {
        RouterError::InvalidArgument(format!("failed to decode GQL parameters: {e}"))
    })?;

    // DML must not appear in the executable part of the plan. For the leading prefix the search
    // operators are stripped before dispatch; for non-leading the full plan is dispatched.
    let executable_plan = match &position {
        SearchPosition::Leading(_) => {
            strip_search_prefix(plan, search_shape_from_position(&position))?
        }
        SearchPosition::NonLeading(_) => plan.clone(),
    };
    if executable_plan.has_dml() {
        return Err(RouterError::InvalidArgument(
            "GQL SEARCH cannot be followed by mutation operators in this slice".into(),
        ));
    }

    let shape = search_shape_from_position(&position);

    let (index_id, mut def) = resolve_vector_index(graph_id, &shape.index_name)?;
    if let SearchOutput::ScoreParts(request) = output {
        // The parts are ranked again under other weights, so the statement must not fix any.
        let fixed = shape
            .text
            .as_ref()
            .is_some_and(|text| text.vector_weight.is_some() || text.text_weight.is_some())
            || shape
                .rerank
                .as_ref()
                .is_some_and(|rerank| rerank.weight_expr.is_some())
            || shape
                .expand
                .as_ref()
                .is_some_and(|expand| expand.weights_expr.is_some());
        if fixed {
            return Err(RouterError::InvalidArgument(
                "search_score_parts ranks with the index's weights: remove WEIGHT and WEIGHTS"
                    .into(),
            ));
        }
        def.search_weights = def.search_weights.patched(&request.weights);
    }
    let top_k = resolve_limit_u32(&shape.limit_expr, &params)?;

    if top_k == 0 || top_k > MAX_VECTOR_SEARCH_TOP_K {
        return Err(RouterError::InvalidArgument(format!(
            "SEARCH LIMIT must be in 1..={MAX_VECTOR_SEARCH_TOP_K}"
        )));
    }
    // Validate that the requested output shape is honest: a vector search exposes the shape its
    // metric defines, and a hybrid search binds its RRF score, which ranks higher-is-better
    // whatever the vector metric.
    let output_kind = shape.output_kind;
    let expand = shape
        .expand
        .as_ref()
        .map(|expand| resolve_expand(expand, &params, def.search_weights.expand()))
        .transpose()?;
    let mut rerank = shape
        .rerank
        .as_ref()
        .map(|rerank| resolve_rerank(rerank, &params, &def, top_k))
        .transpose()?;
    if expand.is_none() && rerank.is_some() {
        // The rows are the hits, ranked by the mixed score.
        if output_kind != SearchOutputKind::Score {
            return Err(RouterError::InvalidArgument(
                "SEARCH ... RERANK binds its mixed score: use SCORE AS, not DISTANCE AS".into(),
            ));
        }
    } else if expand.is_some() {
        // The rows are the reached vertices, ranked by the expansion score.
        if output_kind != SearchOutputKind::Score {
            return Err(RouterError::InvalidArgument(
                "SEARCH ... EXPAND TO binds its expansion score: use SCORE AS, not DISTANCE AS"
                    .into(),
            ));
        }
    } else {
        match (&shape.text, output_kind, def.metric.output_shape()) {
            (Some(_), SearchOutputKind::Score, _)
            | (None, SearchOutputKind::Score, VectorOutputShape::Score)
            | (None, SearchOutputKind::Distance, VectorOutputShape::Distance) => {}
            (Some(_), SearchOutputKind::Distance, _) => {
                return Err(RouterError::InvalidArgument(
                    "a hybrid SEARCH binds its fused score: use SCORE AS, not DISTANCE AS".into(),
                ));
            }
            (None, _, _) => {
                return Err(RouterError::InvalidArgument(format!(
                    "SEARCH output shape {:?} is not supported for metric {:?}",
                    output_kind, def.metric
                )));
            }
        }
    }

    // Resolve the vector target and fail closed on the dynamic dispatch gate before any vector
    // canister call (including the empty-candidate early return below). This keeps GQL SEARCH
    // aligned with the public `vector_search` activation contract.
    let target = def
        .target
        .ok_or_else(|| RouterError::Conflict(format!("vector index {index_id} has no target set")))?
        .canister;
    vector_index_catalog::assert_vector_search_dispatch_ready(graph_id, store, &def)?;

    let bound_anchor = match bound_anchor_variable(&shape.query_expr) {
        Some(anchor) => Some(
            resolve_bound_anchor(
                BoundAnchorContext {
                    plan,
                    search_binding: shape.binding.as_str(),
                    graph_id,
                    params_blob,
                    params: &params,
                    mode,
                    stats,
                    store,
                    caller,
                },
                anchor,
            )
            .await?,
        ),
        None => None,
    };
    let QueryVector {
        bytes: query,
        tokens,
    } = resolve_search_query(
        SearchQueryContext {
            expr: &shape.query_expr,
            params: &params,
            graph_id,
            store,
            index_id,
            target,
            model: def.model,
            model_image: def.model_image,
            rerank: rerank.as_ref().map(|rerank| &rerank.query),
        },
        bound_anchor,
        &mut query_vector,
    )
    .await?;
    // The search embedded the `RERANK FOR` text itself: keep its tokens instead of a second pass.
    if let (Some(rerank), Some(tokens)) = (rerank.as_mut(), tokens) {
        rerank.query = RerankQuery::Tokens(tokens);
    }
    // Model Y: the wire query bytes are always canonical F32 (`dims * 4`), independent of the stored
    // encoding (`I8` stores `dims` bytes, so `def.encoding.stride_bytes(def.dims)` would wrongly
    // reject an I8 search).
    let expected_bytes = def.dims as usize * 4;
    if query.len() != expected_bytes {
        return Err(RouterError::InvalidArgument(format!(
            "SEARCH query byte length {} does not match dims*4 {}",
            query.len(),
            expected_bytes
        )));
    }

    // ADR 0034: a filtered search resolves a bounded label-scoped candidate allowlist from the
    // Property Index before asking Vector Index to rank within that set. The same path
    // is used for leading and non-leading positions once the searched label has been proved.
    let candidate_subjects = match &shape.filter {
        Some(filter) => {
            let label_id = shape.filter_label_id.ok_or_else(|| {
                RouterError::InvalidArgument(
                    "SEARCH ... WHERE requires a statically proved label for the searched binding in this slice".into(),
                )
            })?;
            Some(
                resolve_filtered_candidates(
                    graph_id,
                    store,
                    label_id,
                    &shape.binding,
                    filter,
                    &params,
                )
                .await?,
            )
        }
        None => None,
    };

    let retrieval = match &shape.text {
        None => Retrieval::Vector,
        Some(text) => Retrieval::Hybrid(
            resolve_hybrid_text(
                HybridTextContext {
                    graph_id,
                    store,
                    vector_index: &def,
                    params: &params,
                    candidate_subjects: candidate_subjects.as_deref(),
                },
                text,
                &mut text_ranking,
            )
            .await?,
        ),
    };

    let rewritten_plan;
    let dispatch_plan = if bound_anchor.is_some() {
        let anchor =
            bound_anchor_variable(&shape.query_expr).expect("bound anchor source has a variable");
        rewritten_plan = rewrite_bound_anchor_plan(plan, &query, anchor)?;
        &rewritten_plan
    } else {
        plan
    };

    if let SearchOutput::ScoreParts(request) = output {
        let parts = collect_score_parts(
            graph_id,
            store,
            DeepeningTarget {
                position,
                def,
                query,
                top_k,
                candidate_subjects,
                target,
                retrieval,
                expand,
                rerank,
            },
            vector_search,
            text_ranking,
            late_rerank,
        )
        .await?;
        request.parts.replace(Some(parts));
        return Ok(Some(GqlQueryResult::row_count_only(0)));
    }

    dispatch_deepening_search(
        SearchDispatch {
            plan: dispatch_plan,
            graph_id,
            params_blob,
            params: &params,
            mode,
            stats,
            store,
            caller,
        },
        DeepeningTarget {
            position,
            def,
            query,
            top_k,
            candidate_subjects,
            target,
            retrieval,
            expand,
            rerank,
        },
        vector_search,
        text_ranking,
        late_rerank,
    )
    .await
    .map(Some)
}

// ════════════════════════════════════════════════════════════════════════════════
// Hybrid SEARCH: a TEXT ranking fused with the vector ranking
// ════════════════════════════════════════════════════════════════════════════════

/// The smallest window each index of a hybrid search ranks: fusing two top-10 lists misses
/// documents that one index ranks 11th and the other 1st, so a short `LIMIT` still fuses
/// deeper lists. Larger limits rank `LIMIT` candidates per index, and filters double it.
/// On nine BEIR and MIRACL sets, a window of 20 fused as well as 100 (mean nDCG@10 within
/// 0.002) at a fifth of the ranking work (ADR 0153).
const HYBRID_MIN_RANK_WINDOW: u32 = 20;

/// The per-call candidate cap of a hybrid search: both indexes rank the same window.
const HYBRID_MAX_RANK_WINDOW: u32 = {
    let vector = MAX_VECTOR_SEARCH_FILTER_CANDIDATES as u32;
    if vector < MAX_SEARCH_K {
        vector
    } else {
        MAX_SEARCH_K
    }
};

/// Where a SEARCH's ranked candidates come from.
enum Retrieval {
    /// The vector index alone; each candidate binds its converted score or distance.
    Vector,
    /// The vector index fused with a TEXT index; each candidate binds its fused score.
    Hybrid(HybridText),
}

impl Retrieval {
    /// How many candidates the first round asks each index for, and the per-call cap.
    fn window(&self, top_k: u32) -> (u32, u32) {
        match self {
            Self::Vector => (top_k, MAX_VECTOR_SEARCH_FILTER_CANDIDATES as u32),
            Self::Hybrid(_) => (top_k.max(HYBRID_MIN_RANK_WINDOW), HYBRID_MAX_RANK_WINDOW),
        }
    }
}

/// The TEXT side of a hybrid search.
struct HybridText {
    /// The one live shard: TEXT document keys are its local vertex ids.
    shard_id: ShardId,
    source: HybridTextSource,
    /// `FUSE BY`: score fusion unless the query asks for rank fusion (ADR 0153).
    fusion: SearchFusion,
    /// The `WEIGHT`s of the vector and TEXT rankings (the fusion's defaults without one).
    weights: HybridWeights,
}

/// How much each ranking of a hybrid search counts in the fusion.
#[derive(Clone, Copy, Debug, PartialEq)]
struct HybridWeights {
    vector: FusionWeight,
    text: FusionWeight,
}

impl HybridWeights {
    /// The weights of rankings without a `WEIGHT`: equal under rank fusion, the vector index's
    /// TEXT share and the rest under score fusion (ADR 0153, ADR 0159).
    fn defaults(fusion: SearchFusion, share: TextShare) -> Self {
        match fusion {
            SearchFusion::Rank => Self {
                vector: FusionWeight::ONE,
                text: FusionWeight::ONE,
            },
            SearchFusion::Score => {
                let [vector, text] = FusionWeight::score_shares(share);
                Self { vector, text }
            }
        }
    }
}

/// A hybrid search's fusion when the query names none: score fusion (ADR 0153).
const DEFAULT_SEARCH_FUSION: SearchFusion = SearchFusion::Score;

/// The value of a `WEIGHT` operand: a finite, positive number; `default` without one.
fn resolve_fusion_weight(
    expr: Option<&leaph_gql::ast::Expr>,
    params: &BTreeMap<String, Value>,
    default: FusionWeight,
) -> Result<FusionWeight, RouterError> {
    let Some(expr) = expr else {
        return Ok(default);
    };
    search_operand_value(expr, params, "SEARCH WEIGHT")?
        .as_f64()
        .and_then(FusionWeight::new)
        .ok_or_else(|| {
            RouterError::InvalidArgument(
                "SEARCH WEIGHT must evaluate to a finite positive number".into(),
            )
        })
}

enum HybridTextSource {
    /// Unfiltered: each round asks the TEXT index for its best `n` hits.
    Top {
        target: candid::Principal,
        query: String,
    },
    /// `SEARCH ... WHERE`: TEXT scored every candidate once, best first; each round takes the
    /// first `n`.
    Among(Vec<RankedText>),
}

struct HybridTextContext<'a> {
    graph_id: GraphId,
    store: &'a RouterStore,
    vector_index: &'a vector_index_catalog::VectorIndexDefRecord,
    params: &'a BTreeMap<String, Value>,
    candidate_subjects: Option<&'a [VectorSubject]>,
}

/// Resolves the `TEXT INDEX name FOR query` of a hybrid search: the index must be ready and
/// cover a label the vector index covers, the graph must have one live shard (TEXT keys are its
/// vertex ids), and a filtered search scores its candidates once here.
async fn resolve_hybrid_text<T, Tf>(
    context: HybridTextContext<'_>,
    text: &TextRetrieverPlan,
    text_ranking: &mut T,
) -> Result<HybridText, RouterError>
where
    T: FnMut(TextRankingRequest) -> Tf,
    Tf: Future<Output = Result<Vec<TextHitWire>, RouterError>>,
{
    let HybridTextContext {
        graph_id,
        store,
        vector_index,
        params,
        candidate_subjects,
    } = context;
    let name = text.index_name.join(".");
    let text_def = resolve_named_text_index(graph_id, &name)?;
    if !vector_index.labels.contains(&text_def.label_id) {
        return Err(RouterError::InvalidArgument(format!(
            "TEXT INDEX {name} covers a label the vector index does not; a hybrid SEARCH ranks one label"
        )));
    }
    let target = text_def
        .target
        .ok_or_else(|| RouterError::NotFound(format!("text index {name}")))?;
    let shards = store.list_live_shards_for_graph_id(graph_id)?;
    let [shard] = shards.as_slice() else {
        return Err(RouterError::Conflict(format!(
            "a hybrid SEARCH requires a single live shard for this graph; {} live shards are not supported until multi-shard text fan-out lands",
            shards.len()
        )));
    };
    let query = match search_operand_value(&text.query, params, "SEARCH TEXT INDEX ... FOR")? {
        Value::Text(query) => query,
        _ => {
            return Err(RouterError::InvalidArgument(
                "SEARCH TEXT INDEX ... FOR must evaluate to a string".into(),
            ));
        }
    };
    let fusion = text.fusion.unwrap_or(DEFAULT_SEARCH_FUSION);
    let defaults = HybridWeights::defaults(fusion, vector_index.search_weights.text_share());
    let weights = HybridWeights {
        vector: resolve_fusion_weight(text.vector_weight.as_ref(), params, defaults.vector)?,
        text: resolve_fusion_weight(text.text_weight.as_ref(), params, defaults.text)?,
    };
    let _ = crate::text_sync::admin_flush_text_canister(target).await;
    let source = match candidate_subjects {
        None => HybridTextSource::Top { target, query },
        Some(subjects) => {
            let mut keys: Vec<u64> = subjects
                .iter()
                .filter(|subject| subject.shard_id() == shard.shard_id)
                .map(|subject| {
                    let VectorSubject::Vertex { vertex_id, .. } = *subject;
                    u64::from(vertex_id)
                })
                .collect();
            keys.sort_unstable();
            keys.dedup();
            let hits = text_ranking(TextRankingRequest {
                target,
                query,
                ranking: TextRanking::Among(keys.clone()),
            })
            .await?;
            HybridTextSource::Among(ranked_text_vertices(hits, Some(&keys), u32::MAX)?)
        }
    };
    Ok(HybridText {
        shard_id: shard.shard_id,
        source,
        fusion,
        weights,
    })
}

/// One TEXT hit of a hybrid search round: the vertex and its BM25 score.
#[derive(Clone, Copy, Debug, PartialEq)]
struct TextCandidate {
    subject: VectorSubject,
    score: u32,
}

/// One round of a hybrid search: the TEXT index's best `window` vertices with their scores, and
/// whether it has no more.
async fn hybrid_text_round<T, Tf>(
    text: &HybridText,
    window: u32,
    text_ranking: &mut T,
) -> Result<(Vec<TextCandidate>, bool), RouterError>
where
    T: FnMut(TextRankingRequest) -> Tf,
    Tf: Future<Output = Result<Vec<TextHitWire>, RouterError>>,
{
    let vertices = match &text.source {
        HybridTextSource::Top { target, query } => {
            let hits = text_ranking(TextRankingRequest {
                target: *target,
                query: query.clone(),
                ranking: TextRanking::Top(window),
            })
            .await?;
            ranked_text_vertices(hits, None, window)?
        }
        HybridTextSource::Among(ranked) => ranked
            .iter()
            .copied()
            .take(usize::try_from(window).unwrap_or(usize::MAX))
            .collect(),
    };
    let exhausted = vertices.len() < usize::try_from(window).unwrap_or(usize::MAX);
    let candidates = vertices
        .into_iter()
        .map(|ranked| TextCandidate {
            subject: VectorSubject::Vertex {
                shard_id: text.shard_id,
                vertex_id: ranked.vertex,
            },
            score: ranked.score,
        })
        .collect();
    Ok((candidates, exhausted))
}

/// Fuses the vector and TEXT rankings of one round by the search's fusion and weights; each
/// candidate binds its fused score.
fn hybrid_candidates(
    vector: &[VectorSearchHit],
    text: &[TextCandidate],
    fusion: SearchFusion,
    weights: HybridWeights,
) -> Vec<SearchCandidate> {
    let fused = match fusion {
        SearchFusion::Rank => {
            let vector: Vec<VectorSubject> = vector.iter().map(|hit| hit.subject).collect();
            let text: Vec<VectorSubject> = text.iter().map(|hit| hit.subject).collect();
            reciprocal_rank_fusion(&[
                Ranking {
                    keys: &vector,
                    weight: weights.vector,
                },
                Ranking {
                    keys: &text,
                    weight: weights.text,
                },
            ])
        }
        SearchFusion::Score => {
            // A smaller distance is a better hit under every metric, so its negation is a
            // higher-is-better score; min-max normalization makes the scale irrelevant.
            let vector: Vec<(VectorSubject, f64)> = vector
                .iter()
                .map(|hit| (hit.subject, -f64::from(hit.distance)))
                .collect();
            let text: Vec<(VectorSubject, f64)> = text
                .iter()
                .map(|hit| (hit.subject, f64::from(hit.score)))
                .collect();
            normalized_score_fusion(&[
                Scored {
                    hits: &vector,
                    weight: weights.vector,
                },
                Scored {
                    hits: &text,
                    weight: weights.text,
                },
            ])
        }
    };
    fused
        .into_iter()
        .map(|fused| SearchCandidate {
            subject: fused.key,
            value: fused.score,
        })
        .collect()
}

// ════════════════════════════════════════════════════════════════════════════════
// ADR 0156: SEARCH … EXPAND TO, a bounded PageRank walk from the hits
// ════════════════════════════════════════════════════════════════════════════════

/// An `EXPAND TO` with its limit and weights evaluated.
#[derive(Debug, PartialEq)]
struct ResolvedExpand {
    binding: String,
    label_id: VertexLabelId,
    hops: Option<ExpandHops>,
    limit: u32,
    weights: ExpandWeights,
}

fn resolve_expand(
    shape: &ExpandShape,
    params: &BTreeMap<String, Value>,
    index_weights: ExpandWeights,
) -> Result<ResolvedExpand, RouterError> {
    let limit = resolve_limit_u32(&shape.limit_expr, params)?;
    let max = u32::try_from(search_expand::MAX_CANDIDATES).unwrap_or(u32::MAX);
    if limit > max {
        return Err(RouterError::InvalidArgument(format!(
            "EXPAND LIMIT must be in 1..={max}"
        )));
    }
    let weights = match &shape.weights_expr {
        None => index_weights,
        Some(expr) => resolve_expand_weights(expr, params, index_weights)?,
    };
    Ok(ResolvedExpand {
        binding: shape.binding.clone(),
        label_id: shape.label_id,
        hops: shape.hops,
        limit,
        weights,
    })
}

/// `WEIGHTS { pagerank: g, adjacent: b }`, a record literal or a record parameter; a field it
/// leaves out keeps the index's weight.
fn resolve_expand_weights(
    expr: &leaph_gql::ast::Expr,
    params: &BTreeMap<String, Value>,
    index_weights: ExpandWeights,
) -> Result<ExpandWeights, RouterError> {
    let fields: Vec<(String, Value)> = match &expr.kind {
        ExprKind::RecordLiteral(fields) | ExprKind::RecordConstructor(fields) => fields
            .iter()
            .map(|(name, value)| {
                Ok((
                    name.clone(),
                    search_operand_value(value, params, "EXPAND WEIGHTS field")?,
                ))
            })
            .collect::<Result<_, RouterError>>()?,
        _ => match search_operand_value(expr, params, "EXPAND WEIGHTS")? {
            Value::Record(fields) => fields,
            _ => {
                return Err(RouterError::InvalidArgument(
                    "EXPAND WEIGHTS must be a record such as { pagerank: 1.0, adjacent: 0.3 }"
                        .into(),
                ));
            }
        },
    };
    let mut weights = index_weights;
    for (name, value) in fields {
        let weight = value.as_f64().and_then(ExpandWeight::new).ok_or_else(|| {
            RouterError::InvalidArgument(format!(
                "EXPAND WEIGHTS {name} must be a finite number that is not negative"
            ))
        })?;
        match name.as_str() {
            "pagerank" => weights.pagerank = weight,
            "adjacent" => weights.adjacent = weight,
            _ => {
                return Err(RouterError::InvalidArgument(format!(
                    "EXPAND WEIGHTS has no field {name}: use pagerank and adjacent"
                )));
            }
        }
    }
    Ok(weights)
}

/// The first `top_k` candidates, best first, with their scores scaled into
/// `[EXPAND_HIT_FLOOR, 1]` over those hits.
fn expand_hits(
    candidates: &[SearchCandidate],
    top_k: u32,
    lower_is_better: bool,
) -> Vec<(VectorSubject, f64)> {
    seed_scores(&window_goodness(candidates, top_k, lower_is_better))
}

/// Scores the reached vertices of every shard and keeps the best `limit`, ties by shard and id.
fn score_expanded(
    reached: &[(ShardId, ExpandCandidate)],
    weights: ExpandWeights,
    limit: u32,
) -> Vec<SearchCandidate> {
    let keyed: Vec<((ShardId, u32), ExpandCandidate)> = reached
        .iter()
        .map(|&(shard_id, candidate)| ((shard_id, candidate.local_vertex_id), candidate))
        .collect();
    score_reached(&keyed, weights, limit as usize)
        .into_iter()
        .map(|fused| SearchCandidate {
            subject: VectorSubject::Vertex {
                shard_id: fused.key.0,
                vertex_id: fused.key.1,
            },
            value: fused.score,
        })
        .collect()
}

fn subject_key(subject: VectorSubject) -> (ShardId, u32) {
    let VectorSubject::Vertex {
        shard_id,
        vertex_id,
    } = subject;
    (shard_id, vertex_id)
}

/// Sends each live shard its hits, scores what the walks reached, and runs the tail plan over
/// the best `limit` reached vertices. The walk reads edges the caller may not see, so authz has
/// already demanded the whole graph (ADR 0156); the result is truncated when a shard's walk hit
/// its edge budget or candidate cap.
async fn dispatch_expanded_search(
    dispatch: SearchDispatch<'_>,
    shape: &SearchShape,
    expand: &ResolvedExpand,
    hits: &[(VectorSubject, f64)],
) -> Result<GqlQueryResult, RouterError> {
    let SearchDispatch {
        plan,
        graph_id,
        params_blob,
        mode,
        store,
        caller,
        ..
    } = dispatch;
    let (reached, truncated) = walk_expand(graph_id, store, expand, hits).await?;
    let candidates = score_expanded(&reached, expand.weights, expand.limit);

    let stripped_plan = strip_search_prefix(plan, shape)?;
    let stripped_plan_blob =
        leaph_gql_planner::wire::encode_block_plans(std::slice::from_ref(&stripped_plan), false)
            .map_err(|e| RouterError::InvalidArgument(e.to_string()))?;
    let seeds_by_shard = build_search_seeds(
        &expand.binding,
        &shape.output_alias,
        &[expand.label_id],
        &candidates,
    )?;
    let mut result = dispatch_search_read_plan(SearchReadPlan {
        graph_id,
        stripped_plan_blob: &stripped_plan_blob,
        stripped_plan: &stripped_plan,
        seeds_by_shard,
        params_blob,
        mode,
        store,
        caller,
    })
    .await?;
    cap_result_rows(&mut result, expand.limit)?;
    Ok(result.with_truncated(truncated))
}

/// Sends each live shard the hits it owns and collects what the walks reached, and whether a
/// shard's walk hit its edge budget or candidate cap.
async fn walk_expand(
    graph_id: GraphId,
    store: &RouterStore,
    expand: &ResolvedExpand,
    hits: &[(VectorSubject, f64)],
) -> Result<(Vec<(ShardId, ExpandCandidate)>, bool), RouterError> {
    let mut by_shard: BTreeMap<ShardId, Vec<ExpandHit>> = BTreeMap::new();
    for &(subject, score) in hits {
        let (shard_id, local_vertex_id) = subject_key(subject);
        by_shard.entry(shard_id).or_default().push(ExpandHit {
            local_vertex_id,
            score,
        });
    }
    let mut reached = Vec::new();
    let mut truncated = false;
    for shard in store.list_live_shards_for_graph_id(graph_id)? {
        let Some(hits) = by_shard.remove(&shard.shard_id) else {
            continue;
        };
        let result = crate::graph_client::search_expand_on_graph(
            shard.graph_canister,
            SearchExpandArgs {
                hits,
                target_label_id: expand.label_id.raw(),
                hops: expand.hops,
            },
        )
        .await
        .map_err(RouterError::InvalidArgument)?;
        truncated |= result.truncated;
        reached.extend(
            result
                .candidates
                .into_iter()
                .map(|candidate| (shard.shard_id, candidate)),
        );
    }
    Ok((reached, truncated))
}

// ════════════════════════════════════════════════════════════════════════════════
// ADR 0157: SEARCH … RERANK, late interaction over the search's window
// ════════════════════════════════════════════════════════════════════════════════

/// Most passages one `RERANK` scores: each carries 2.3 KB of token vectors through the vector and
/// inference canisters' 2 MB replies, and about 0.13M multiply-adds of `MaxSim` per query token.
const MAX_RERANK_PASSAGES: u32 = 400;

/// A `RERANK` with its query text and weight evaluated.
#[derive(Debug, PartialEq)]
struct ResolvedRerank {
    query: RerankQuery,
    weight: f64,
    passages: u32,
}

fn resolve_rerank(
    shape: &RerankShape,
    params: &BTreeMap<String, Value>,
    def: &vector_index_catalog::VectorIndexDefRecord,
    top_k: u32,
) -> Result<ResolvedRerank, RouterError> {
    if def.late.is_none() {
        return Err(RouterError::InvalidArgument(
            "SEARCH ... RERANK needs a vector index created with OPTIONS { late_interaction: \
             'residual2_d64_c128' }, which keeps each passage's token vectors"
                .into(),
        ));
    }
    // The token vectors were encoded from one text property; reading them for another would
    // score the hits against the wrong text.
    match def.source.as_deref() {
        Some(source) if source == shape.property => {}
        Some(source) => {
            return Err(RouterError::InvalidArgument(format!(
                "RERANK ... ON reads the index's source property {source}, not {}",
                shape.property
            )));
        }
        None => {
            return Err(RouterError::InvalidArgument(
                "SEARCH ... RERANK needs a vector index whose OPTIONS name its source property"
                    .into(),
            ));
        }
    }
    let text = match search_operand_value(&shape.query_expr, params, "RERANK FOR")? {
        Value::Text(text) => text,
        _ => {
            return Err(RouterError::InvalidArgument(
                "RERANK FOR must be a string: the text the hits are re-scored against".into(),
            ));
        }
    };
    let weight = match &shape.weight_expr {
        None => def.search_weights.rerank_weight().get(),
        Some(expr) => search_operand_value(expr, params, "RERANK WEIGHT")?
            .as_f64()
            .filter(|w| (0.0..=1.0).contains(w))
            .ok_or_else(|| {
                RouterError::InvalidArgument("RERANK WEIGHT must be a number in 0..=1".into())
            })?,
    };
    let passages = u32::from(def.search_weights.rerank_passages().get());
    if top_k.saturating_mul(passages) > MAX_RERANK_PASSAGES {
        return Err(RouterError::InvalidArgument(format!(
            "SEARCH ... RERANK reads at most {} hits (LIMIT)",
            MAX_RERANK_PASSAGES / passages
        )));
    }
    Ok(ResolvedRerank {
        query: RerankQuery::Text(text),
        weight,
        passages,
    })
}

/// The first `top_k` candidates with higher-is-better values.
fn window_goodness(
    candidates: &[SearchCandidate],
    top_k: u32,
    lower_is_better: bool,
) -> Vec<(VectorSubject, f64)> {
    candidates
        .iter()
        .take(top_k as usize)
        .map(|candidate| {
            let goodness = if lower_is_better {
                -candidate.value
            } else {
                candidate.value
            };
            (candidate.subject, goodness)
        })
        .collect()
}

/// What one round of a search's first stage asks.
struct FirstRoundSearch<'a> {
    def: &'a vector_index_catalog::VectorIndexDefRecord,
    query: &'a [u8],
    top_k: u32,
    candidate_subjects: Option<Vec<VectorSubject>>,
    target: candid::Principal,
    retrieval: &'a Retrieval,
}

/// One round of a search's first stage: each index's window and the candidates ranked from them.
struct FirstRound {
    /// The vector index's window, nearest first.
    hits: Vec<VectorSearchHit>,
    /// The TEXT index's window of a hybrid search, best first.
    text: Option<Vec<TextCandidate>>,
    /// The candidates, best first: fused, or the vector hits in the metric's shape.
    candidates: Vec<SearchCandidate>,
    /// Neither index holds more.
    exhausted: bool,
}

/// Asks each index for the first window of `search` (an empty allowlist asks nothing) and ranks
/// the candidates.
async fn first_round<V, Vf, T, Tf>(
    search: FirstRoundSearch<'_>,
    vector_search: &mut V,
    text_ranking: &mut T,
) -> Result<FirstRound, RouterError>
where
    V: FnMut(candid::Principal, VectorSearchRequest) -> Vf,
    Vf: Future<Output = Result<gleaph_graph_kernel::vector_index::VectorSearchResult, RouterError>>,
    T: FnMut(TextRankingRequest) -> Tf,
    Tf: Future<Output = Result<Vec<TextHitWire>, RouterError>>,
{
    let FirstRoundSearch {
        def,
        query,
        top_k,
        candidate_subjects,
        target,
        retrieval,
    } = search;
    if matches!(&candidate_subjects, Some(subjects) if subjects.is_empty()) {
        return Ok(FirstRound {
            hits: Vec::new(),
            text: None,
            candidates: Vec::new(),
            exhausted: true,
        });
    }
    let (window, _) = retrieval.window(top_k);
    let search_req = VectorSearchRequest {
        index_id: def.index_id,
        query: query.to_vec(),
        encoding: def.encoding,
        dims: def.dims,
        metric: def.metric,
        top_k: window,
        candidate_subjects,
    };
    let hits = vector_search(target, search_req).await?.hits;
    let vector_exhausted = hits.len() < window as usize;
    Ok(match retrieval {
        Retrieval::Vector => FirstRound {
            candidates: vector_candidates(&hits, def.metric)?,
            hits,
            text: None,
            exhausted: vector_exhausted,
        },
        Retrieval::Hybrid(text) => {
            let (text_ranked, text_exhausted) =
                hybrid_text_round(text, window, text_ranking).await?;
            FirstRound {
                candidates: hybrid_candidates(&hits, &text_ranked, text.fusion, text.weights),
                hits,
                text: Some(text_ranked),
                exhausted: vector_exhausted && text_exhausted,
            }
        }
    })
}

/// A `search_score_parts` call (ADR 0159): the weights it searches with over the index's, and
/// the parts once collected.
pub(crate) struct ScorePartsRequest {
    weights: SearchWeightsPatch,
    parts: std::cell::RefCell<Option<SearchScoreParts>>,
}

impl ScorePartsRequest {
    pub(crate) fn new(weights: SearchWeightsPatch) -> Self {
        Self {
            weights,
            parts: std::cell::RefCell::new(None),
        }
    }

    /// The parts the search collected; `None` when the query had no `SEARCH`.
    pub(crate) fn into_parts(self) -> Option<SearchScoreParts> {
        self.parts.into_inner()
    }
}

/// What a search returns: its rows, or the parts `gleaph search tune` re-ranks.
#[derive(Clone, Copy)]
pub(crate) enum SearchOutput<'a> {
    Rows,
    ScoreParts(&'a ScorePartsRequest),
}

/// The most passages per vertex `search_score_parts` reports: the largest `rerank_passages`.
const PARTS_MAX_PASSAGES: u32 = RerankPassages::MAX as u32;

/// Collects what a leading `SEARCH` sees before it weighs anything: both windows with raw scores,
/// every window vertex's passage `MaxSim`, and, for `EXPAND TO`, what the walk seeded by the
/// search (ranked with `def`'s weights) reached. Nothing reads rows, so authorization is the
/// caller's catalog capability, checked by the entry point.
async fn collect_score_parts<V, Vf, T, Tf, L, Lf>(
    graph_id: GraphId,
    store: &RouterStore,
    target_search: DeepeningTarget,
    mut vector_search: V,
    mut text_ranking: T,
    mut late_rerank: L,
) -> Result<SearchScoreParts, RouterError>
where
    L: FnMut(LateRerankRequest) -> Lf,
    Lf: Future<Output = Result<Vec<Vec<f32>>, RouterError>>,
    V: FnMut(candid::Principal, VectorSearchRequest) -> Vf,
    Vf: Future<Output = Result<gleaph_graph_kernel::vector_index::VectorSearchResult, RouterError>>,
    T: FnMut(TextRankingRequest) -> Tf,
    Tf: Future<Output = Result<Vec<TextHitWire>, RouterError>>,
{
    let DeepeningTarget {
        position,
        def,
        query,
        top_k,
        candidate_subjects,
        target,
        retrieval,
        expand,
        rerank,
    } = target_search;
    if !matches!(position, SearchPosition::Leading(_)) {
        return Err(RouterError::InvalidArgument(
            "search_score_parts needs the SEARCH to lead the query".into(),
        ));
    }
    let FirstRound {
        hits,
        text,
        candidates,
        ..
    } = first_round(
        FirstRoundSearch {
            def: &def,
            query: &query,
            top_k,
            candidate_subjects,
            target,
            retrieval: &retrieval,
        },
        &mut vector_search,
        &mut text_ranking,
    )
    .await?;
    // Every vertex either window holds can reach RERANK's window under some fusion weight.
    let mut union: Vec<VectorSubject> = hits.iter().map(|hit| hit.subject).collect();
    for candidate in text.iter().flatten() {
        if !union.contains(&candidate.subject) {
            union.push(candidate.subject);
        }
    }
    let late = match &rerank {
        Some(rerank) if !union.is_empty() => {
            let width = u32::try_from(union.len()).unwrap_or(u32::MAX);
            let passages = (MAX_RERANK_PASSAGES / width).min(PARTS_MAX_PASSAGES);
            if passages == 0 {
                return Err(RouterError::InvalidArgument(format!(
                    "search_score_parts reads at most {MAX_RERANK_PASSAGES} passages: lower LIMIT"
                )));
            }
            let scores = late_rerank(LateRerankRequest {
                target,
                index_id: def.index_id,
                model: def.model.ok_or_else(|| {
                    RouterError::InvalidArgument(
                        "SEARCH ... RERANK needs an index with a model".into(),
                    )
                })?,
                image: def.model_image,
                query_tokens: rerank.query.clone(),
                query: query.clone(),
                subjects: union.clone(),
                passages,
            })
            .await?;
            Some((union.clone(), scores, passages))
        }
        Some(_) => Some((Vec::new(), Vec::new(), 1)),
        None => None,
    };

    let expand_parts = match &expand {
        Some(expand) if !candidates.is_empty() => {
            // The walk is seeded as a query with these weights seeds it.
            let mut lower_is_better = matches!(&retrieval, Retrieval::Vector)
                && def.metric.output_shape() == VectorOutputShape::Distance;
            let seeded = match (&rerank, &late) {
                (Some(rerank), Some((subjects, scores, _))) => {
                    let window = window_goodness(&candidates, top_k, lower_is_better);
                    let passages = usize::try_from(rerank.passages).unwrap_or(usize::MAX);
                    let best: Vec<Option<f32>> = window
                        .iter()
                        .map(|(subject, _)| {
                            subjects
                                .iter()
                                .position(|s| s == subject)
                                .and_then(|i| scores.get(i))
                                .and_then(|scores| best_passage(scores, passages))
                        })
                        .collect();
                    lower_is_better = false;
                    mix_rerank(&window, &best, rerank.weight)
                        .into_iter()
                        .map(|fused| SearchCandidate {
                            subject: fused.key,
                            value: fused.score,
                        })
                        .collect()
                }
                _ => candidates.clone(),
            };
            let seeds = expand_hits(&seeded, top_k, lower_is_better);
            let (reached, truncated) = walk_expand(graph_id, store, expand, &seeds).await?;
            Some((expand.limit, reached, truncated))
        }
        Some(expand) => Some((expand.limit, Vec::new(), false)),
        None => None,
    };

    // The vertex table, in the order the Router breaks ties by.
    let mut subjects: Vec<VectorSubject> = union.clone();
    if let Some((_, reached, _)) = &expand_parts {
        subjects.extend(
            reached
                .iter()
                .map(|(shard_id, candidate)| VectorSubject::Vertex {
                    shard_id: *shard_id,
                    vertex_id: candidate.local_vertex_id,
                }),
        );
    }
    subjects.sort_unstable();
    subjects.dedup();
    // Every subject above is in the table, so the search always finds it.
    let vertex = |subject: VectorSubject| -> PartsVertex {
        let position = subjects.binary_search(&subject).unwrap_or_default();
        PartsVertex::try_from(position).unwrap_or(PartsVertex::MAX)
    };
    let key = store.graph_element_id_encoding_key(graph_id)?;
    let vertices = subjects
        .iter()
        .map(|&subject| {
            let (shard_id, local_vertex_id) = subject_key(subject);
            gleaph_graph_kernel::federation::encode_global_vertex_id(
                &key,
                gleaph_graph_kernel::federation::GlobalVertexId::new(
                    shard_id,
                    local_vertex_id.into(),
                ),
            )
            .0
            .to_vec()
        })
        .collect();

    let index_name = index_name_catalog::index_name(graph_id, def.index_name_id)
        .ok_or_else(|| RouterError::Internal("vector index has no name".into()))?;
    Ok(SearchScoreParts {
        index_name,
        weights: def.search_weights,
        tuned: def.tuned.clone(),
        model_image: def.model_image,
        limit: top_k,
        metric: def.metric,
        vector: hits
            .iter()
            .map(|hit| VectorPart {
                vertex: vertex(hit.subject),
                distance: hit.distance,
            })
            .collect(),
        text: match (&retrieval, text) {
            (Retrieval::Hybrid(hybrid), Some(text)) => Some(TextParts {
                fusion: match hybrid.fusion {
                    SearchFusion::Score => PartsFusion::Score,
                    SearchFusion::Rank => PartsFusion::Rank,
                },
                hits: text
                    .iter()
                    .map(|hit| TextPart {
                        vertex: vertex(hit.subject),
                        score: hit.score,
                    })
                    .collect(),
            }),
            _ => None,
        },
        late: late.map(|(subjects, scores, passages)| LateParts {
            passages,
            hits: subjects
                .into_iter()
                .zip(scores)
                .map(|(subject, passages)| LatePart {
                    vertex: vertex(subject),
                    passages,
                })
                .collect(),
        }),
        expand: expand_parts.map(|(limit, reached, truncated)| ExpandParts {
            limit,
            reached: reached
                .into_iter()
                .map(|(shard_id, candidate)| ReachedPart {
                    vertex: vertex(VectorSubject::Vertex {
                        shard_id,
                        vertex_id: candidate.local_vertex_id,
                    }),
                    candidate,
                })
                .collect(),
            truncated,
        }),
        vertices,
    })
}

/// Runs the tail plan over the re-scored window, best first, and keeps `top_k` rows; the result is
/// truncated when authorization dropped rows and the index held more candidates.
async fn dispatch_reranked_search(
    dispatch: SearchDispatch<'_>,
    shape: &SearchShape,
    candidates: &[SearchCandidate],
    top_k: u32,
    exhausted: bool,
) -> Result<GqlQueryResult, RouterError> {
    let SearchDispatch {
        plan,
        graph_id,
        params_blob,
        mode,
        store,
        caller,
        ..
    } = dispatch;
    let stripped_plan = strip_search_prefix(plan, shape)?;
    let stripped_plan_blob =
        leaph_gql_planner::wire::encode_block_plans(std::slice::from_ref(&stripped_plan), false)
            .map_err(|e| RouterError::InvalidArgument(e.to_string()))?;
    let taken = &candidates[..candidates.len().min(top_k as usize)];
    let seeds_by_shard = build_search_seeds(
        &shape.binding,
        &shape.output_alias,
        &shape.required_label_ids,
        taken,
    )?;
    let mut result = dispatch_search_read_plan(SearchReadPlan {
        graph_id,
        stripped_plan_blob: &stripped_plan_blob,
        stripped_plan: &stripped_plan,
        seeds_by_shard,
        params_blob,
        mode,
        store,
        caller,
    })
    .await?;
    cap_result_rows(&mut result, top_k)?;
    let truncated = result.row_count < u64::from(top_k) && !exhausted;
    Ok(result.with_truncated(truncated))
}

// ════════════════════════════════════════════════════════════════════════════════
// ADR 0078: authz-aware iterative deepening
// ════════════════════════════════════════════════════════════════════════════════

/// Why a deepening search stopped after a finished round (ADR 0078; `NonLeading` per ADR 0092).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeepeningStop {
    /// At least k authorized rows were observed; not truncated.
    Converged,
    /// The vector index returned fewer candidates than requested: the candidate universe
    /// holds fewer than k authorized rows.
    CandidatesExhausted,
    /// ADR 0092 (`NonLeading` only): cumulative `chain_survivors == cumulative dispatched`
    /// and both below k — the global top-k was consumed with no chain loss, so the join was
    /// sparse. Complete, non-truncated answer (ADR 0034).
    Sparsity,
    /// The next round would exceed the query instruction budget bound.
    BudgetExhausted,
}

/// Cumulative ADR 0092 chain-survivor totals across deepening rounds, per shard aggregated
/// to sums (multi-shard graphs).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ChainReceiptTotals {
    dispatched: u64,
    chain_survivors: u64,
}

/// Read one round's ADR 0092 chain-survivor receipt from an execution result and aggregate
/// the per-shard entries into sums. Fail-closed: a SEARCH-bearing execution MUST carry the
/// receipt (both graph and router ship from one tree), so an absent receipt is a bug and
/// must never degrade the convergence signal — `None` is rejected outright. Receipts are
/// ephemeral in-memory deepening-control metadata; this only ever reads them.
fn search_chain_receipt_totals(result: &GqlQueryResult) -> Result<ChainReceiptTotals, RouterError> {
    let Some(receipt) = &result.search_chain_receipt else {
        return Err(RouterError::InvalidArgument(
            "SEARCH-bearing execution returned no chain-survivor receipt (ADR 0092): fail-closed"
                .into(),
        ));
    };
    let mut totals = ChainReceiptTotals::default();
    for entry in receipt {
        totals.dispatched += entry.dispatched;
        totals.chain_survivors += entry.chain_survivors;
    }
    Ok(totals)
}

/// Classify one finished round (ADR 0078, **Leading** SEARCH). `None` means another
/// round may run: fewer than k authorized rows were observed while both the candidate
/// universe and the budget still have room. Convergence is checked first so an
/// exhausted-looking page behind a satisfied result never sets the marker.
///
/// Leading SEARCH emits one result row per surviving search hit, so joined row count and
/// hit count coincide and `row_count` is the convergence signal.
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "ratchet: replace these flags with an enum parameter"
)]
fn deepening_stop(
    authorized_rows: u64,
    top_k: u32,
    candidates_exhausted: bool,
    next_round_allowed: bool,
) -> Option<DeepeningStop> {
    if authorized_rows >= u64::from(top_k) {
        return Some(DeepeningStop::Converged);
    }
    if !next_round_allowed {
        return Some(DeepeningStop::BudgetExhausted);
    }
    if candidates_exhausted {
        return Some(DeepeningStop::CandidatesExhausted);
    }
    None
}

/// Classify one finished round for a **`NonLeading`** SEARCH on the ADR 0092 receipt
/// criterion, cumulative across rounds (per shard aggregated to sums by the caller). The
/// graph executor reports per shard how many dispatched candidates passed the lowered
/// authorization/policy chain at the SEARCH binding, so the classifier can distinguish the
/// two loss modes the joined `row_count` conflates:
///
/// - cumulative `chain_survivors >= k` → `Converged`: complete answer. The join output is
///   **never capped** at the call site (ADR 0034 join multiplicity: one surviving hit may
///   join to many prefix rows).
/// - cumulative `survivors < cumulative dispatched` → observed authorization loss (ADR 0082
///   recovery): keep deepening while the budget allows — `None`.
/// - cumulative `survivors == cumulative dispatched` and `< k` → the global top-k was
///   consumed with no chain loss, so the join is sparse → `Sparsity`: complete,
///   **non-truncated** answer even when fewer than k rows joined (ADR 0034: a
///   globally-nearest hit that legitimately joins to nothing yields an empty,
///   non-truncated answer).
/// - candidate exhaustion with survivors < k → `CandidatesExhausted`: the fully-consumed
///   candidate universe is a **complete, non-truncated** answer for `NonLeading` receipts;
///   only budget exhaustion truncates (ADR 0092 exhaustion rule).
/// - budget exhaustion with survivors < k → `BudgetExhausted`: truncated — more candidates
///   exist beyond the budget bound.
#[expect(
    clippy::fn_params_excessive_bools,
    reason = "ratchet: replace these flags with an enum parameter"
)]
fn non_leading_deepening_stop(
    totals: ChainReceiptTotals,
    top_k: u32,
    candidates_exhausted: bool,
    next_round_allowed: bool,
) -> Option<DeepeningStop> {
    if totals.chain_survivors >= u64::from(top_k) {
        return Some(DeepeningStop::Converged);
    }
    if !next_round_allowed {
        return Some(DeepeningStop::BudgetExhausted);
    }
    if candidates_exhausted {
        return Some(DeepeningStop::CandidatesExhausted);
    }
    if totals.chain_survivors < totals.dispatched {
        // Authorization loss observed at the lowered chain: deepen to recover k authorized
        // rows (ADR 0082).
        return None;
    }
    // No loss observed and fewer than k survivors: the join was sparse over the consumed
    // top-k — a complete answer, not a reason to deepen.
    Some(DeepeningStop::Sparsity)
}

/// Cap materialized rows at `cap` (ADR 0078 "return exactly k"): deepening can
/// observe more authorized survivors than the requested k, and GQL LIMIT is an
/// upper-bound contract, so the deterministic prefix of materialized rows is kept.
/// Count-only results carry no materialized rows and are returned untouched.
pub(crate) fn cap_result_rows(result: &mut GqlQueryResult, cap: u32) -> Result<(), RouterError> {
    window_result_rows(result, 0, cap)
}

/// Keep rows `skip..skip + take` of the materialized rows, in order: the OFFSET/LIMIT window of
/// a ranked result whose rows arrive best first. Count-only results carry no materialized rows
/// and are returned untouched.
pub(crate) fn window_result_rows(
    result: &mut GqlQueryResult,
    skip: u32,
    take: u32,
) -> Result<(), RouterError> {
    let Some(blob) = result.rows_blob.take() else {
        return Ok(());
    };
    let mut rows = decode_rows_blob(&blob)
        .map_err(|e| RouterError::InvalidArgument(format!("failed to decode search rows: {e}")))?;
    let skip = (skip as usize).min(rows.rows.len());
    if skip == 0 && rows.rows.len() <= take as usize {
        result.rows_blob = Some(blob);
        return Ok(());
    }
    rows.rows.drain(..skip);
    rows.rows.truncate(take as usize);
    result.row_count = rows.rows.len() as u64;
    result.rows_blob = Some(encode_rows_blob(&rows).map_err(|e| {
        RouterError::InvalidArgument(format!("failed to encode capped search rows: {e}"))
    })?);
    Ok(())
}

/// Execute one accepted SEARCH through the ADR 0078 deepening loop: each round requests
/// `crate::deepening::request_size(top_k, r, …)` candidates, dispatches the ordinary tail plan with
/// those seeds (grant coverage and lowered policy predicates filter inside normal
/// execution), and stops on convergence, candidate exhaustion, or the budget bound.
/// Non-converged stops attach the explicit truncated marker.
/// What a SEARCH runs against: the plan and the graph it reads, plus the routing facts around it.
///
/// These eight were positional arguments here and in the ordinary tail path; every one is a distinct concept (two different maps, a
/// stats view and the store), and nothing about their types says which is which.
pub(crate) struct SearchDispatch<'a> {
    pub(crate) plan: &'a PhysicalPlan,
    pub(crate) graph_id: GraphId,
    pub(crate) params_blob: &'a [u8],
    pub(crate) params: &'a BTreeMap<String, Value>,
    pub(crate) mode: GqlExecutionMode,
    pub(crate) stats: &'a RouterGraphStats,
    pub(crate) store: &'a RouterStore,
    pub(crate) caller: candid::Principal,
}

/// Where a SEARCH looks and how deep: the resolved position, the index definition, the query bytes and the candidate envelope.
struct DeepeningTarget {
    position: SearchPosition,
    def: vector_index_catalog::VectorIndexDefRecord,
    query: Vec<u8>,
    top_k: u32,
    candidate_subjects: Option<Vec<VectorSubject>>,
    target: candid::Principal,
    retrieval: Retrieval,
    /// `EXPAND TO`: one round of hits seeds a walk whose reached vertices are the rows.
    expand: Option<ResolvedExpand>,
    /// `RERANK`: one round of hits, re-scored, before `EXPAND TO` or as the rows.
    rerank: Option<ResolvedRerank>,
}

async fn dispatch_deepening_search<V, Vf, T, Tf, L, Lf>(
    dispatch: SearchDispatch<'_>,
    target_search: DeepeningTarget,
    mut vector_search: V,
    mut text_ranking: T,
    mut late_rerank: L,
) -> Result<GqlQueryResult, RouterError>
where
    L: FnMut(LateRerankRequest) -> Lf,
    Lf: Future<Output = Result<Vec<Vec<f32>>, RouterError>>,
    V: FnMut(candid::Principal, VectorSearchRequest) -> Vf,
    Vf: Future<Output = Result<gleaph_graph_kernel::vector_index::VectorSearchResult, RouterError>>,
    T: FnMut(TextRankingRequest) -> Tf,
    Tf: Future<Output = Result<Vec<TextHitWire>, RouterError>>,
{
    let SearchDispatch {
        plan,
        graph_id,
        params_blob,
        params,
        mode,
        stats,
        store,
        caller,
    } = dispatch;
    let DeepeningTarget {
        position,
        def,
        query,
        top_k,
        candidate_subjects,
        target,
        retrieval,
        expand,
        rerank,
    } = target_search;
    if expand.is_some() || rerank.is_some() {
        let SearchPosition::Leading(shape) = &position else {
            return Err(RouterError::InvalidArgument(
                "SEARCH ... EXPAND TO and RERANK must lead the query".into(),
            ));
        };
        // One round of hits: `EXPAND TO` walks from them and `RERANK` reorders them, so neither
        // deepens past authorization loss (the rows may fall short of LIMIT; ADR 0156, 0157).
        let mut lower_is_better = matches!(&retrieval, Retrieval::Vector)
            && def.metric.output_shape() == VectorOutputShape::Distance;
        let FirstRound {
            candidates,
            exhausted,
            ..
        } = first_round(
            FirstRoundSearch {
                def: &def,
                query: &query,
                top_k,
                candidate_subjects,
                target,
                retrieval: &retrieval,
            },
            &mut vector_search,
            &mut text_ranking,
        )
        .await?;
        let candidates = match &rerank {
            Some(rerank) if !candidates.is_empty() => {
                let window = window_goodness(&candidates, top_k, lower_is_better);
                let request = LateRerankRequest {
                    target,
                    index_id: def.index_id,
                    model: def.model.ok_or_else(|| {
                        RouterError::InvalidArgument(
                            "SEARCH ... RERANK needs an index with a model".into(),
                        )
                    })?,
                    image: def.model_image,
                    query_tokens: rerank.query.clone(),
                    query,
                    subjects: window.iter().map(|(subject, _)| *subject).collect(),
                    passages: rerank.passages,
                };
                let passages = usize::try_from(rerank.passages).unwrap_or(usize::MAX);
                let late: Vec<Option<f32>> = late_rerank(request)
                    .await?
                    .iter()
                    .map(|scores| best_passage(scores, passages))
                    .collect();
                lower_is_better = false;
                mix_rerank(&window, &late, rerank.weight)
                    .into_iter()
                    .map(|fused| SearchCandidate {
                        subject: fused.key,
                        value: fused.score,
                    })
                    .collect()
            }
            _ => candidates,
        };
        let Some(expand) = expand else {
            return dispatch_reranked_search(
                SearchDispatch {
                    plan,
                    graph_id,
                    params_blob,
                    params,
                    mode,
                    stats,
                    store,
                    caller,
                },
                shape,
                &candidates,
                top_k,
                exhausted,
            )
            .await;
        };
        let hits = expand_hits(&candidates, top_k, lower_is_better);
        return dispatch_expanded_search(
            SearchDispatch {
                plan,
                graph_id,
                params_blob,
                params,
                mode,
                stats,
                store,
                caller,
            },
            shape,
            &expand,
            &hits,
        )
        .await;
    }
    let (first_window, window_cap) = retrieval.window(top_k);
    // Position-static dispatch artifacts are prepared once: the leading tail plan is
    // stripped and encoded a single time, and every round re-seeds it with fresh
    // candidates. The non-leading plan blob is likewise encoded once.
    // Both arms read the position, and the rounds loop; the match borrows it.
    let leading_tail = match &position {
        SearchPosition::Leading(shape) => {
            let stripped_plan = strip_search_prefix(plan, shape)?;
            let stripped_plan_blob = leaph_gql_planner::wire::encode_block_plans(
                std::slice::from_ref(&stripped_plan),
                false,
            )
            .map_err(|e| RouterError::InvalidArgument(e.to_string()))?;
            Some((
                stripped_plan,
                stripped_plan_blob,
                shape.binding.clone(),
                shape.output_alias.clone(),
                shape.required_label_ids.clone(),
            ))
        }
        SearchPosition::NonLeading(_) => None,
    };
    let full_plan_blob = match position {
        SearchPosition::NonLeading(_) => Some(
            leaph_gql_planner::wire::encode_block_plans(std::slice::from_ref(plan), false)
                .map_err(|e| RouterError::InvalidArgument(e.to_string()))?,
        ),
        SearchPosition::Leading(_) => None,
    };

    // An empty resolved allowlist skips the vector canister entirely (ADR 0034):
    // zero candidates exhaust the universe at round 0 while the empty-seed dispatch below
    // still preserves the global aggregate contract.
    let allowlist_is_empty = matches!(&candidate_subjects, Some(subjects) if subjects.is_empty());

    let mut round: u32 = 0;
    // ADR 0092: cumulative chain-survivor totals across deepening rounds (NonLeading).
    let mut cumulative = ChainReceiptTotals::default();
    loop {
        let request_size = crate::deepening::request_size(first_window, round, window_cap);
        let hits: Vec<VectorSearchHit> = if allowlist_is_empty {
            Vec::new()
        } else {
            let search_req = VectorSearchRequest {
                index_id: def.index_id,
                query: query.clone(),
                encoding: def.encoding,
                dims: def.dims,
                metric: def.metric,
                top_k: request_size,
                candidate_subjects: candidate_subjects.clone(),
            };
            vector_search(target, search_req).await?.hits
        };
        let vector_exhausted = hits.len() < request_size as usize;
        let (candidates, candidates_exhausted) = match &retrieval {
            Retrieval::Vector => (vector_candidates(&hits, def.metric)?, vector_exhausted),
            Retrieval::Hybrid(text) => {
                let (text_ranked, text_exhausted) =
                    hybrid_text_round(text, request_size, &mut text_ranking).await?;
                (
                    hybrid_candidates(&hits, &text_ranked, text.fusion, text.weights),
                    vector_exhausted && text_exhausted,
                )
            }
        };

        let mut gql_result = match position {
            SearchPosition::Leading(_) => {
                let (stripped_plan, stripped_plan_blob, binding, alias, required_label_ids) =
                    leading_tail.as_ref().expect("leading artifacts prepared");
                let seeds_by_shard =
                    build_search_seeds(binding, alias, required_label_ids, &candidates)?;
                dispatch_search_read_plan(SearchReadPlan {
                    graph_id,
                    stripped_plan_blob,
                    stripped_plan,
                    seeds_by_shard,
                    params_blob,
                    mode,
                    store,
                    caller,
                })
                .await?
            }
            SearchPosition::NonLeading(ref leading_shape_unused) => {
                let resolved_search_by_shard = build_resolved_search_wires(
                    &leading_shape_unused.binding,
                    &leading_shape_unused.output_alias,
                    &candidates,
                    graph_id,
                    store,
                )?;
                crate::gql::dispatch_plan_blob_with_search(
                    crate::gql::DispatchRequest {
                        graph_id,
                        plan_blob: full_plan_blob.as_deref().expect("non-leading plan blob"),
                        plans: std::slice::from_ref(plan),
                        pmap: params,
                        params: params_blob,
                        mode,
                        client_mutation_key: None,
                        stats,
                        preflight: None,
                        page: None,
                    },
                    Some(resolved_search_by_shard),
                    caller,
                )
                .await?
            }
        };

        match position {
            SearchPosition::Leading(_) => match deepening_stop(
                gql_result.row_count,
                top_k,
                candidates_exhausted,
                crate::deepening::may_start_round(round + 1),
            ) {
                None => round += 1,
                Some(DeepeningStop::Converged) => {
                    // Leading rows map 1:1 onto surviving hits, so the k-prefix cap is the
                    // ADR 0078 "return exactly k" contract.
                    cap_result_rows(&mut gql_result, top_k)?;
                    return Ok(gql_result.with_truncated(false));
                }
                Some(DeepeningStop::Sparsity) => {
                    // Leading rows map 1:1 onto surviving hits, so a k-prefix-converged join
                    // can never be sparse while short of k; this variant is unreachable on the
                    // Leading classifier.
                    unreachable!("deepening_stop never reports sparsity for Leading SEARCH")
                }
                Some(DeepeningStop::CandidatesExhausted | DeepeningStop::BudgetExhausted) => {
                    debug_assert!(
                        gql_result.row_count < u64::from(top_k),
                        "non-converged stops require fewer than k authorized rows"
                    );
                    return Ok(gql_result.with_truncated(true));
                }
            },
            SearchPosition::NonLeading(_) => {
                // ADR 0092: convergence runs on the chain-survivor receipt, cumulative
                // across rounds (per shard aggregated to sums). The receipt distinguishes
                // authorization loss (deepen — ADR 0082) from join sparsity (stop,
                // complete — ADR 0034). The join output is never capped: join multiplicity
                // (ADR 0034) means a k-hit join can legitimately produce more than k rows, so
                // capping here would destroy contract-correct multiplicities.
                let round_totals = search_chain_receipt_totals(&gql_result)?;
                cumulative.dispatched += round_totals.dispatched;
                cumulative.chain_survivors += round_totals.chain_survivors;
                match non_leading_deepening_stop(
                    cumulative,
                    top_k,
                    candidates_exhausted,
                    crate::deepening::may_start_round(round + 1),
                ) {
                    None => round += 1,
                    Some(DeepeningStop::Converged) => {
                        // NO cap_result_rows here: Leading truncates to the k-prefix (rows
                        // map 1:1 onto hits), but a NonLeading join multiplies each surviving
                        // hit across its prefix rows and truncation would violate join
                        // multiplicity (ADR 0034; see the regression covered by
                        // non_leading_search_global_top_k_computed_before_join).
                        return Ok(gql_result.with_truncated(false));
                    }
                    // Sparsity and candidate exhaustion are both complete answers for
                    // NonLeading receipts: the candidate universe was fully consumed with no
                    // chain loss (sparsity) or at all (exhaustion) — only budget exhaustion
                    // truncates (ADR 0092).
                    Some(DeepeningStop::Sparsity | DeepeningStop::CandidatesExhausted) => {
                        return Ok(gql_result.with_truncated(false));
                    }
                    Some(DeepeningStop::BudgetExhausted) => {
                        return Ok(gql_result.with_truncated(true));
                    }
                }
            }
        }
    }
}

fn search_shape_from_position(position: &SearchPosition) -> &SearchShape {
    match position {
        SearchPosition::Leading(shape) | SearchPosition::NonLeading(shape) => shape,
    }
}

/// One accepted SEARCH ... WHERE equality predicate on the searched binding.
///
/// The property side is normalized to `(property_name)`. The value side is the literal or
/// parameter expression; it is resolved once against the decoded parameters at execution time.
#[derive(Debug)]
struct SearchFilterArm {
    property_name: String,
    value_expr: leaph_gql::ast::Expr,
}

/// One accepted SEARCH ... WHERE range predicate on the searched binding.
///
/// The operator is normalized so that the predicate reads `binding.property OP value`.
#[derive(Debug, Clone)]
struct SearchFilterRange {
    property_name: String,
    op: leaph_gql::ast::CmpOp,
    value_expr: leaph_gql::ast::Expr,
}

/// ADR 0034: any bounded number of same-binding equality conjuncts on distinct properties, exactly
/// one numeric range predicate, exactly two same-property range predicates forming one lower and
/// one upper bound, one of those range shapes combined with one or more equality predicates on
/// distinct properties, a same-property pure equality disjunction, a cross-property pure equality
/// disjunction where property names may repeat or differ, a same-property pure numeric range
/// disjunction, a cross-property pure numeric range disjunction, or a heterogeneous disjunction
/// whose leaves may independently be equality or one-sided numeric range comparisons. The router
/// enforces the provider-specific eight-arm disjunction limit and distinct-property rules for
/// conjunctions; the planner is provider-neutral. Range-disjunction arms may target different
/// properties, and the router merges encoded intervals only within each resolved property id before
/// walking the union of sources.
#[derive(Debug)]
enum SearchFilterDisjunctionArm {
    Equality(SearchFilterArm),
    Range(SearchFilterRange),
}

#[derive(Debug)]
enum SearchFilter {
    Equality(Vec<SearchFilterArm>),
    Range(Vec<SearchFilterRange>),
    Mixed(Vec<SearchFilterArm>, Vec<SearchFilterRange>),
    /// ADR 0034: a same-binding disjunction of two to sixteen comparison arms. Each leaf is
    /// independently either an equality comparison or a one-sided numeric range comparison;
    /// property names may repeat or differ across arms and across comparison kinds. The planner
    /// accepts any number of OR-connected comparison arms; the router enforces the 2..=16 execution
    /// bound, proves an active index per arm, normalizes equality sources and range intervals per
    /// property id, and executes the union through the shared bounded candidate collector.
    Disjunction(Vec<SearchFilterDisjunctionArm>),
}

/// Maximum number of `OR`-connected comparison arms the Router will execute as a bounded union of
/// Property Index sources. This is a single Router-owned fan-out bound for equality, range, and
/// heterogeneous disjunctions, independent from the Property Index intersection limit. Source
/// normalization may reduce the number of distinct sources actually walked, but the syntactic arm
/// count is bounded here before normalization.
const MAX_SEARCH_FILTER_DISJUNCTION_ARMS: usize = 16;

#[derive(Debug)]
struct SearchShape {
    binding: String,
    index_name: Vec<Str>,
    query_expr: leaph_gql::ast::Expr,
    /// The full-text index of a hybrid search, ranked alongside the vector index.
    text: Option<TextRetrieverPlan>,
    limit_expr: leaph_gql::ast::Expr,
    output_alias: String,
    output_kind: SearchOutputKind,
    required_label_ids: Vec<VertexLabelId>,
    /// Label used for property-index candidate filtering. For a leading filtered search this is
    /// the leading labeled `NodeScan`; for a non-leading filtered search it is derived from the
    /// top-level prefix operators that statically prove exactly one positive label for the
    /// searched binding.
    filter_label_id: Option<VertexLabelId>,
    filter: Option<SearchFilter>,
    /// `EXPAND TO`: the walk from the hits to the vertices the search returns (ADR 0156).
    expand: Option<ExpandShape>,
    /// `RERANK FOR q ON b.p [WEIGHT w]`: the hits re-scored by late interaction (ADR 0157).
    rerank: Option<RerankShape>,
}

/// `RERANK FOR query ON binding.property [WEIGHT w]`.
#[derive(Debug)]
struct RerankShape {
    query_expr: leaph_gql::ast::Expr,
    /// The property `ON` names; it must be the index's `source`.
    property: String,
    weight_expr: Option<leaph_gql::ast::Expr>,
}

/// `EXPAND TO (binding:label) HOPS n LIMIT k [WEIGHTS w]` with its label resolved.
#[derive(Debug)]
struct ExpandShape {
    binding: String,
    label_id: VertexLabelId,
    hops: Option<ExpandHops>,
    limit_expr: leaph_gql::ast::Expr,
    weights_expr: Option<leaph_gql::ast::Expr>,
}

#[derive(Debug)]
enum SearchPosition {
    Leading(SearchShape),
    NonLeading(SearchShape),
}

/// Removes top-level `CartesianProduct` nodes by concatenating their left and right branches in
/// order. A cartesian product is a nested-loop concatenation, so this preserves row semantics while
/// exposing a right-hand `SEARCH` to the top-level search classifier.
fn flatten_cartesian_products(ops: Vec<PlanOp>) -> Vec<PlanOp> {
    ops.into_iter()
        .flat_map(|op| match op {
            PlanOp::CartesianProduct { left, right } => flatten_cartesian_products(left)
                .into_iter()
                .chain(flatten_cartesian_products(right))
                .collect::<Vec<_>>(),
            other => vec![other],
        })
        .collect()
}

fn analyze_search_shape(
    plan: &PhysicalPlan,
    graph_id: GraphId,
    store: &RouterStore,
) -> Result<SearchPosition, RouterError> {
    // Classify the single supported SEARCH shape. Leading (Slice 3) is a NodeScan + Search
    // prefix; non-leading (Slice 5) is a single top-level Search with both preceding and
    // following operators. Every other shape is rejected fail-closed.
    if let [first, second, tail @ ..] = plan.ops()
        && let (
            PlanOp::NodeScan {
                variable,
                label,
                property_projection: _,
            },
            PlanOp::Search {
                binding,
                provider,
                output,
            },
        ) = (first, second)
        && variable == binding
    {
        if tail.iter().any(op_contains_search) {
            return Err(RouterError::InvalidArgument(
                "GQL SEARCH must appear exactly once as the leading prefix in this slice".into(),
            ));
        }
        if tail.is_empty() {
            return Err(RouterError::InvalidArgument(
                "GQL SEARCH plan has no tail after the vector-search prefix".into(),
            ));
        }
        let filter_label_id = label
            .as_ref()
            .map(|label| resolve_vertex_label_id(graph_id, store, label))
            .transpose()?;
        let shape = extract_shape_from_search_op(
            graph_id,
            store,
            binding.as_ref(),
            provider,
            output,
            label.as_ref(),
            filter_label_id,
        )?;
        if shape.filter.is_some() && shape.filter_label_id.is_none() {
            return Err(RouterError::InvalidArgument(
                "SEARCH ... WHERE requires a labeled leading search in this slice".into(),
            ));
        }
        return Ok(SearchPosition::Leading(shape));
    }

    let top_level_search_count = plan
        .ops()
        .iter()
        .filter(|op| matches!(op, PlanOp::Search { .. }))
        .count();
    let has_nested_search = plan
        .ops()
        .iter()
        .filter(|op| !matches!(op, PlanOp::Search { .. }))
        .any(op_contains_search);
    if top_level_search_count != 1 || has_nested_search {
        return Err(RouterError::InvalidArgument(
            "GQL SEARCH must appear exactly once at the top level and not be nested or repeated in this slice"
                .into(),
        ));
    }

    let search_idx = plan
        .ops()
        .iter()
        .position(|op| matches!(op, PlanOp::Search { .. }))
        .expect("exactly one top-level Search");
    if search_idx == 0 || search_idx == plan.ops().len() - 1 {
        return Err(RouterError::InvalidArgument(
            "GQL non-leading SEARCH must have both preceding and following operators".into(),
        ));
    }

    let PlanOp::Search {
        binding,
        provider,
        output,
    } = plan.ops()[search_idx].clone()
    else {
        unreachable!("position returned a Search op");
    };

    let filter_label_id = if provider.filter().is_some() {
        Some(prove_searched_label(
            plan,
            graph_id,
            store,
            binding.as_ref(),
            search_idx,
        )?)
    } else {
        None
    };

    let shape = extract_shape_from_search_op(
        graph_id,
        store,
        binding.as_ref(),
        &provider,
        &output,
        None,
        filter_label_id,
    )?;
    if shape.expand.is_some() {
        return Err(RouterError::InvalidArgument(
            "SEARCH ... EXPAND TO must lead the query: its rows are the reached vertices".into(),
        ));
    }
    if shape.rerank.is_some() {
        return Err(RouterError::InvalidArgument(
            "SEARCH ... RERANK must lead the query: it reorders the search's own rows".into(),
        ));
    }
    Ok(SearchPosition::NonLeading(shape))
}

/// Inspect the top-level prefix `plan.ops()[..search_idx]` and prove exactly one positive simple
/// label for `binding`. Accepts a labeled `NodeScan` for the binding or a `PropertyFilter` whose
/// predicates contain `IsLabeled(binding, label, negated: false)`. Rejects zero labels, multiple
/// distinct labels, negated labels, dynamic/nested label expressions, or any prefix operator that
/// rebinds the searched variable after the accepted proof.
fn prove_searched_label(
    plan: &PhysicalPlan,
    graph_id: GraphId,
    store: &RouterStore,
    binding: &str,
    search_idx: usize,
) -> Result<VertexLabelId, RouterError> {
    let mut proven_label: Option<VertexLabelId> = None;
    let mut proof_idx: Option<usize> = None;

    for (idx, op) in plan.ops()[..search_idx].iter().enumerate() {
        match op {
            PlanOp::NodeScan {
                variable,
                label: Some(label),
                ..
            } if variable.as_ref() == binding => {
                let label_id = resolve_vertex_label_id(graph_id, store, label)?;
                match proven_label {
                    Some(existing) if existing != label_id => {
                        return Err(RouterError::InvalidArgument(
                            "SEARCH ... WHERE prefix proves multiple distinct labels for the searched binding".into(),
                        ));
                    }
                    Some(_) => {}
                    None => {
                        proven_label = Some(label_id);
                        proof_idx = Some(idx);
                    }
                }
            }
            PlanOp::PropertyFilter { predicates, .. }
            | PlanOp::ExpandFilter {
                dst_filter: predicates,
                ..
            } => {
                // PropertyFilter and ExpandFilter both carry conjunctive predicates on bound
                // vertices; either can provide a positive simple label proof for the searched
                // binding.
                for predicate in predicates {
                    match &predicate.kind {
                        ExprKind::IsLabeled {
                            expr,
                            label,
                            negated: false,
                        } if matches!(&expr.kind, ExprKind::Variable(name) if name == binding) => {
                            let label_name = require_simple_label_name(label)?;
                            let label_id = resolve_vertex_label_id(
                                graph_id,
                                store,
                                &NodeLabelRef::new(label_name),
                            )?;
                            match proven_label {
                                Some(existing) if existing != label_id => {
                                    return Err(RouterError::InvalidArgument(
                                        "SEARCH ... WHERE prefix proves multiple distinct labels for the searched binding".into(),
                                    ));
                                }
                                Some(_) => {}
                                None => {
                                    proven_label = Some(label_id);
                                    proof_idx = Some(idx);
                                }
                            }
                        }
                        ExprKind::IsLabeled {
                            expr,
                            negated: true,
                            ..
                        } if matches!(&expr.kind, ExprKind::Variable(name) if name == binding) => {
                            return Err(RouterError::InvalidArgument(
                                "SEARCH ... WHERE label proof must not be negated".into(),
                            ));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    // Fail closed if a later prefix operator rebinds the searched variable after the accepted proof.
    if let Some(proof) = proof_idx {
        for op in &plan.ops()[proof + 1..search_idx] {
            if op_writes_variable(op, binding) {
                return Err(RouterError::InvalidArgument(
                    "SEARCH ... WHERE label proof is invalidated by a later prefix operator rebinding the searched binding".into(),
                ));
            }
        }
    }

    match proven_label {
        Some(label_id) => Ok(label_id),
        None => Err(RouterError::InvalidArgument(
            "SEARCH ... WHERE requires a statically proved label for the searched binding in this slice".into(),
        )),
    }
}

/// Return true if `op` writes `variable` at the top level or inside a nested subplan that the
/// router search proof analyzer inspects. Used only for fail-closed rebind detection.
fn op_writes_variable(op: &PlanOp, variable: &str) -> bool {
    fn subplan_writes_variable(ops: &[PlanOp], variable: &str) -> bool {
        ops.iter().any(|op| op_writes_variable(op, variable))
    }

    match op {
        PlanOp::NodeScan { variable: v, .. }
        | PlanOp::IndexScan { variable: v, .. }
        | PlanOp::EdgeIndexScan { variable: v, .. } => v.as_ref() == variable,
        PlanOp::ConditionalIndexScan {
            fallback_variable: v,
            ..
        } => v.as_ref() == variable,
        PlanOp::Expand { edge, dst, .. } | PlanOp::ExpandFilter { edge, dst, .. } => {
            edge.as_ref() == variable || dst.as_ref() == variable
        }
        PlanOp::EdgeBindEndpoints {
            edge, near, far, ..
        } => edge.as_ref() == variable || near.as_ref() == variable || far.as_ref() == variable,
        PlanOp::Let { bindings } => bindings.iter().any(|b| b.variable == variable),
        PlanOp::OptionalMatch { sub_plan }
        | PlanOp::UseGraph {
            sub_plan: Some(sub_plan),
            ..
        } => subplan_writes_variable(sub_plan, variable),
        PlanOp::InlineProcedureCall { sub_plan, .. } => {
            subplan_writes_variable(sub_plan.ops(), variable)
        }
        PlanOp::HashJoin { left, right, .. } | PlanOp::CartesianProduct { left, right, .. } => {
            subplan_writes_variable(left, variable) || subplan_writes_variable(right, variable)
        }
        PlanOp::SetOperation { right, .. } => subplan_writes_variable(right.ops(), variable),
        _ => false,
    }
}

/// A positive label proof must name exactly one simple label. Wildcard, conjunction, disjunction,
/// and negation are rejected because the Router needs a single router-issued `VertexLabelId` to
/// scope the Property Index candidate lookup.
fn require_simple_label_name(expr: &leaph_gql::types::LabelExpr) -> Result<&str, RouterError> {
    match expr {
        leaph_gql::types::LabelExpr::Name(name) => Ok(name.as_str()),
        _ => Err(RouterError::InvalidArgument(
            "SEARCH ... WHERE label proof must be a simple positive label name".into(),
        )),
    }
}

fn extract_shape_from_search_op(
    graph_id: GraphId,
    store: &RouterStore,
    binding: &str,
    provider: &SearchProviderPlan,
    output: &SearchOutputPlan,
    node_scan_label: Option<&NodeLabelRef>,
    filter_label_id: Option<VertexLabelId>,
) -> Result<SearchShape, RouterError> {
    let SearchProviderPlan::VectorIndex {
        index_name,
        query,
        text,
        limit,
        filter,
        expand,
        rerank,
    } = provider;

    let required_label_ids = node_scan_label
        .map(|label| resolve_vertex_label_id(graph_id, store, label))
        .transpose()?
        .into_iter()
        .collect();

    let filter = filter
        .as_ref()
        .map(|expr| extract_search_filter(binding, expr))
        .transpose()?;

    let expand = expand
        .as_deref()
        .map(|expand| -> Result<ExpandShape, RouterError> {
            let label_id = store
                .lookup_vertex_label_id(graph_id, expand.label.as_ref())
                .map_err(|e| {
                    RouterError::InvalidArgument(format!("EXPAND label {}: {e}", expand.label))
                })?;
            Ok(ExpandShape {
                binding: expand.binding.to_string(),
                label_id,
                hops: expand.hops.map(|hops| match hops {
                    leaph_gql_planner::plan::SearchExpandHops::One => ExpandHops::One,
                    leaph_gql_planner::plan::SearchExpandHops::Two => ExpandHops::Two,
                }),
                limit_expr: expand.limit.clone(),
                weights_expr: expand.weights.clone(),
            })
        })
        .transpose()?;

    let rerank = rerank.as_deref().map(|rerank| RerankShape {
        query_expr: rerank.query.clone(),
        property: rerank.property.to_string(),
        weight_expr: rerank.weight.clone(),
    });

    Ok(SearchShape {
        binding: binding.to_string(),
        index_name: index_name.clone(),
        query_expr: query.clone(),
        text: text.as_deref().cloned(),
        limit_expr: limit.clone(),
        output_alias: output.alias.to_string(),
        output_kind: output.kind,
        required_label_ids,
        filter_label_id,
        filter,
        expand,
        rerank,
    })
}

/// Extract an accepted SEARCH ... WHERE predicate from the planner-validated filter
/// expression. The planner already guaranteed exactly one side is `binding.property` and the
/// other is a literal or parameter, so this function only normalizes which side is which and
/// distinguishes equality arms from one or two range arms.
fn extract_search_filter(
    binding: &str,
    expr: &leaph_gql::ast::Expr,
) -> Result<SearchFilter, RouterError> {
    // First check for any OR-connected disjunction of comparison arms. This path now covers
    // pure equality disjunctions (Slices 15/16), pure range disjunctions (Slices 17/18), and
    // heterogeneous equality/range disjunctions (Slice 19) through one shared classifier. A
    // single equality or range leaf is intentionally left to the conjunction path below.
    if let Some(arms) = try_extract_disjunction(binding, expr) {
        if arms.len() > MAX_SEARCH_FILTER_DISJUNCTION_ARMS {
            return Err(RouterError::InvalidArgument(format!(
                "SEARCH ... WHERE disjunction supports at most {MAX_SEARCH_FILTER_DISJUNCTION_ARMS} OR-connected arms in this slice"
            )));
        }
        return Ok(SearchFilter::Disjunction(arms));
    }

    let leaves = collect_and_leaves(expr);
    if leaves.is_empty() {
        return Err(RouterError::InvalidArgument(
            "SEARCH ... WHERE requires at least one predicate".into(),
        ));
    }

    // A top-level OR that did not match the shared disjunction extractor contains an unsupported
    // leaf (nested logical operator, computed operand, non-comparison, etc.). Report a clear
    // shape error before falling through to the conjunction classifier.
    if matches!(&expr.kind, ExprKind::Or(..)) {
        return Err(RouterError::InvalidArgument(
            "SEARCH ... WHERE OR-connected arms must be equality or range comparisons between a property of the searched binding and a literal or parameter in this slice".into(),
        ));
    }

    let mut predicates = Vec::with_capacity(leaves.len());
    for leaf in &leaves {
        predicates.push(split_search_predicate(binding, leaf)?);
    }

    let equality_count = predicates
        .iter()
        .filter(|p| matches!(p, SearchPredicate::Equality(..)))
        .count();
    let range_count = predicates
        .iter()
        .filter(|p| matches!(p, SearchPredicate::Range(..)))
        .count();

    if equality_count == predicates.len() {
        let arms: Vec<SearchFilterArm> = predicates
            .into_iter()
            .map(|p| match p {
                SearchPredicate::Equality(property_name, value_expr) => SearchFilterArm {
                    property_name,
                    value_expr,
                },
                SearchPredicate::Range(..) => unreachable!(),
            })
            .collect();
        validate_pure_equality_arms(&arms)?;
        Ok(SearchFilter::Equality(arms))
    } else if range_count == predicates.len() {
        let ranges: Vec<SearchFilterRange> = predicates
            .into_iter()
            .map(|p| match p {
                SearchPredicate::Range(property_name, op, value_expr) => SearchFilterRange {
                    property_name,
                    op,
                    value_expr,
                },
                SearchPredicate::Equality(..) => unreachable!(),
            })
            .collect();
        validate_search_filter_ranges(&ranges)
            .map_err(|e| RouterError::InvalidArgument(e.clone()))?;
        Ok(SearchFilter::Range(ranges))
    } else if equality_count >= 1
        && (1..=2).contains(&range_count)
        && predicates.len() == equality_count + range_count
    {
        // Slice 14: N-way equality (N >= 1) plus one one-sided range or one two-sided range
        // on a different property of the searched binding.
        let mut arms: Vec<SearchFilterArm> = Vec::with_capacity(equality_count);
        let mut ranges: Vec<SearchFilterRange> = Vec::with_capacity(range_count);
        for p in predicates {
            match p {
                SearchPredicate::Equality(property_name, value_expr) => {
                    arms.push(SearchFilterArm {
                        property_name,
                        value_expr,
                    });
                }
                SearchPredicate::Range(property_name, op, value_expr) => {
                    ranges.push(SearchFilterRange {
                        property_name,
                        op,
                        value_expr,
                    });
                }
            }
        }
        validate_pure_equality_arms(&arms)?;
        validate_search_filter_ranges(&ranges)
            .map_err(|e| RouterError::InvalidArgument(e.clone()))?;
        let range_property = ranges[0].property_name.clone();
        if arms.iter().any(|arm| arm.property_name == range_property) {
            return Err(RouterError::InvalidArgument(
                "SEARCH ... WHERE mixed equality/range arms must refer to distinct properties"
                    .into(),
            ));
        }
        Ok(SearchFilter::Mixed(arms, ranges))
    } else {
        Err(RouterError::InvalidArgument(
            "SEARCH ... WHERE does not support this equality/range mixture in this slice".into(),
        ))
    }
}

fn validate_pure_equality_arms(arms: &[SearchFilterArm]) -> Result<(), RouterError> {
    let mut seen = std::collections::HashSet::new();
    for arm in arms {
        if !seen.insert(arm.property_name.clone()) {
            return Err(RouterError::InvalidArgument(
                "SEARCH ... WHERE equality conjuncts must refer to distinct properties".into(),
            ));
        }
    }
    if arms.len() > MAX_EQUALITY_INTERSECTION_ARMS {
        return Err(RouterError::InvalidArgument(format!(
            "SEARCH ... WHERE supports at most {MAX_EQUALITY_INTERSECTION_ARMS} equality conjuncts in this slice"
        )));
    }
    Ok(())
}

fn validate_search_filter_ranges(ranges: &[SearchFilterRange]) -> Result<(), String> {
    fn is_lower(op: leaph_gql::ast::CmpOp) -> bool {
        matches!(op, leaph_gql::ast::CmpOp::Gt | leaph_gql::ast::CmpOp::Ge)
    }
    fn is_upper(op: leaph_gql::ast::CmpOp) -> bool {
        matches!(op, leaph_gql::ast::CmpOp::Lt | leaph_gql::ast::CmpOp::Le)
    }

    if ranges.len() == 1 {
        if !is_lower(ranges[0].op) && !is_upper(ranges[0].op) {
            return Err("SEARCH ... WHERE range must be <, <=, >, or >=".into());
        }
        return Ok(());
    }
    if ranges.len() != 2 {
        return Err("SEARCH ... WHERE supports at most two range predicates in this slice".into());
    }
    if ranges[0].property_name != ranges[1].property_name {
        return Err(
            "SEARCH ... WHERE two-sided range requires both predicates to refer to the same property"
                .into(),
        );
    }
    let first_lower = is_lower(ranges[0].op);
    let second_lower = is_lower(ranges[1].op);
    if first_lower == second_lower {
        return Err(
            "SEARCH ... WHERE two-sided range requires one lower bound (> or >=) and one upper bound (< or <=)"
                .into(),
        );
    }
    Ok(())
}

enum SearchPredicate {
    Equality(String, leaph_gql::ast::Expr),
    Range(String, leaph_gql::ast::CmpOp, leaph_gql::ast::Expr),
}

fn split_search_predicate(
    binding: &str,
    expr: &leaph_gql::ast::Expr,
) -> Result<SearchPredicate, RouterError> {
    fn is_bound_property(expr: &leaph_gql::ast::Expr, binding: &str) -> Option<String> {
        match &expr.kind {
            ExprKind::PropertyAccess {
                expr: base,
                property,
            } => {
                if matches!(
                    &base.kind,
                    ExprKind::Variable(name) if name == binding
                ) {
                    Some(property.clone())
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    fn is_literal_or_parameter(expr: &leaph_gql::ast::Expr) -> bool {
        matches!(&expr.kind, ExprKind::Literal(_) | ExprKind::Parameter(_))
    }

    let ExprKind::Compare { left, op, right } = &expr.kind else {
        return Err(RouterError::InvalidArgument(
            "SEARCH ... WHERE must be a comparison predicate".into(),
        ));
    };

    match op {
        leaph_gql::ast::CmpOp::Eq => {
            if let Some(property) = is_bound_property(left, binding)
                && is_literal_or_parameter(right)
            {
                return Ok(SearchPredicate::Equality(property, *right.clone()));
            }
            if let Some(property) = is_bound_property(right, binding)
                && is_literal_or_parameter(left)
            {
                return Ok(SearchPredicate::Equality(property, *left.clone()));
            }
        }
        leaph_gql::ast::CmpOp::Lt
        | leaph_gql::ast::CmpOp::Le
        | leaph_gql::ast::CmpOp::Gt
        | leaph_gql::ast::CmpOp::Ge => {
            if let Some(property) = is_bound_property(left, binding)
                && is_literal_or_parameter(right)
            {
                return Ok(SearchPredicate::Range(property, *op, *right.clone()));
            }
            if let Some(property) = is_bound_property(right, binding)
                && is_literal_or_parameter(left)
            {
                // Normalize reversed operand order by inverting the operator.
                let normalized_op = match op {
                    leaph_gql::ast::CmpOp::Lt => leaph_gql::ast::CmpOp::Gt,
                    leaph_gql::ast::CmpOp::Le => leaph_gql::ast::CmpOp::Ge,
                    leaph_gql::ast::CmpOp::Gt => leaph_gql::ast::CmpOp::Lt,
                    leaph_gql::ast::CmpOp::Ge => leaph_gql::ast::CmpOp::Le,
                    _ => unreachable!(),
                };
                return Ok(SearchPredicate::Range(
                    property,
                    normalized_op,
                    *left.clone(),
                ));
            }
        }
        leaph_gql::ast::CmpOp::Ne => {}
    }

    Err(RouterError::InvalidArgument(
        "SEARCH ... WHERE must compare a property of the searched binding with a literal or parameter".into(),
    ))
}

fn collect_and_leaves(expr: &leaph_gql::ast::Expr) -> Vec<leaph_gql::ast::Expr> {
    fn walk(expr: &leaph_gql::ast::Expr, out: &mut Vec<leaph_gql::ast::Expr>) {
        match &expr.kind {
            ExprKind::And(left, right) => {
                walk(left, out);
                walk(right, out);
            }
            _ => out.push(expr.clone()),
        }
    }
    let mut out = Vec::new();
    walk(expr, &mut out);
    out
}

fn collect_or_leaves(expr: &leaph_gql::ast::Expr) -> Vec<leaph_gql::ast::Expr> {
    fn walk(expr: &leaph_gql::ast::Expr, out: &mut Vec<leaph_gql::ast::Expr>) {
        match &expr.kind {
            ExprKind::Or(left, right) => {
                walk(left, out);
                walk(right, out);
            }
            _ => out.push(expr.clone()),
        }
    }
    let mut out = Vec::new();
    walk(expr, &mut out);
    out
}

/// Try to extract a same-binding comparison disjunction. An OR-connected chain with at least
/// two leaves is accepted when every leaf is either an equality comparison or a one-sided numeric
/// range comparison (`<`, `<=`, `>`, `>=`) between a property of the searched binding and a literal
/// or parameter. This single extractor covers the pure equality, pure range, and heterogeneous
/// equality/range disjunctions (ADR 0034). A single equality or range leaf is intentionally
/// left to the conjunction path.
fn try_extract_disjunction(
    binding: &str,
    expr: &leaph_gql::ast::Expr,
) -> Option<Vec<SearchFilterDisjunctionArm>> {
    let leaves = collect_or_leaves(expr);
    if leaves.len() < 2 {
        return None;
    }
    let mut arms = Vec::with_capacity(leaves.len());
    for leaf in &leaves {
        match split_search_predicate(binding, leaf) {
            Ok(SearchPredicate::Equality(property_name, value_expr)) => {
                arms.push(SearchFilterDisjunctionArm::Equality(SearchFilterArm {
                    property_name,
                    value_expr,
                }));
            }
            Ok(SearchPredicate::Range(property_name, op, value_expr)) => {
                arms.push(SearchFilterDisjunctionArm::Range(SearchFilterRange {
                    property_name,
                    op,
                    value_expr,
                }));
            }
            Err(_) => return None,
        }
    }
    Some(arms)
}

fn op_contains_search(op: &PlanOp) -> bool {
    match op {
        PlanOp::Search { .. } => true,
        PlanOp::OptionalMatch { sub_plan }
        | PlanOp::UseGraph {
            sub_plan: Some(sub_plan),
            ..
        } => sub_plan.iter().any(op_contains_search),
        PlanOp::HashJoin { left, right, .. } | PlanOp::CartesianProduct { left, right } => {
            left.iter().any(op_contains_search) || right.iter().any(op_contains_search)
        }
        PlanOp::InlineProcedureCall { sub_plan, .. } => {
            sub_plan.ops().iter().any(op_contains_search)
        }
        PlanOp::SetOperation { right, .. } => right.ops().iter().any(op_contains_search),
        _ => false,
    }
}

fn resolve_vertex_label_id(
    graph_id: GraphId,
    store: &RouterStore,
    label: &NodeLabelRef,
) -> Result<VertexLabelId, RouterError> {
    store
        .lookup_vertex_label_id(graph_id, label.as_ref())
        .map_err(|e| RouterError::InvalidArgument(format!("SEARCH label {}: {e}", label.as_ref())))
}

fn resolve_vector_index(
    graph_id: GraphId,
    index_name_parts: &[Str],
) -> Result<(u32, vector_index_catalog::VectorIndexDefRecord), RouterError> {
    let name = index_name_parts.join(".");
    let index_name_id = index_name_catalog::lookup_index_name_id(graph_id, &name)
        .ok_or_else(|| RouterError::NotFound(format!("vector index {name}")))?;
    let def = vector_index_catalog::get_vector_index_by_name_id(graph_id, index_name_id)
        .ok_or_else(|| RouterError::NotFound(format!("vector index {name}")))?;
    Ok((def.index_id, def))
}

/// Resolves the `SEARCH ... FOR` source. A plain bytes literal/parameter keeps the existing
/// client-supplied embedding path. A string is embedded with the model the index names. A
/// `$anchor.embedding` field access is the BY-ID anchor path: the vector canister owns the anchor
/// bytes, so the Router reads them from the same index that will be searched instead of trusting
/// a client-supplied vector.
struct SearchQueryContext<'a> {
    expr: &'a leaph_gql::ast::Expr,
    params: &'a BTreeMap<String, Value>,
    graph_id: GraphId,
    store: &'a RouterStore,
    index_id: u32,
    target: candid::Principal,
    model: Option<EmbeddingModelId>,
    /// The image the index's vectors were embedded with; a text is embedded with the same one.
    model_image: Option<[u8; 32]>,
    /// What `RERANK` compares the hits with; a `FOR` text equal to it also keeps its tokens.
    rerank: Option<&'a RerankQuery>,
}

async fn resolve_search_query<E, Ef>(
    ctx: SearchQueryContext<'_>,
    bound_anchor: Option<VectorSubject>,
    query_vector: &mut E,
) -> Result<QueryVector, RouterError>
where
    E: FnMut(QueryVectorSource) -> Ef,
    Ef: Future<Output = Result<Option<QueryVector>, RouterError>>,
{
    let subject = match bound_anchor {
        Some(subject) => Some(subject),
        None => resolve_anchor_subject(ctx.expr, ctx.params, ctx.graph_id, ctx.store)?,
    };
    let Some(subject) = subject else {
        return match search_query_value(ctx.expr, ctx.params, ctx.model)? {
            SearchQueryValue::Vector(bytes) => Ok(QueryVector {
                bytes,
                tokens: None,
            }),
            SearchQueryValue::Text { model, text } => {
                let tokens = match ctx.rerank {
                    Some(RerankQuery::Text(rerank)) if *rerank == text => QueryTokens::Keep,
                    _ => QueryTokens::Skip,
                };
                query_vector(QueryVectorSource::Text {
                    model,
                    image: ctx.model_image,
                    text,
                    tokens,
                })
                .await?
                .ok_or_else(|| {
                    RouterError::Internal("the inference canister returned no vector".into())
                })
            }
        };
    };
    query_vector(QueryVectorSource::Anchor {
        target: ctx.target,
        index_id: ctx.index_id,
        subject,
    })
    .await?
    .ok_or_else(|| {
        RouterError::InvalidArgument(
            "SEARCH FOR anchor.embedding: anchor has no live embedding in this index".into(),
        )
    })
}

/// Returns the variable name when the source is `variable.embedding`.
fn bound_anchor_variable(expr: &leaph_gql::ast::Expr) -> Option<&str> {
    let ExprKind::PropertyAccess {
        expr: base,
        property,
    } = &expr.kind
    else {
        return None;
    };
    if property != "embedding" {
        return None;
    }
    match &base.kind {
        ExprKind::Variable(variable) => Some(variable.as_str()),
        _ => None,
    }
}

/// Rewrites a plan that used a bound `anchor.embedding` source so the Graph dispatch sees only
/// stored properties and a concrete query vector: the virtual `embedding` field is removed from the
/// anchor scan projection and the Search provider's query becomes a bytes literal. Every other
/// operator is kept, so the anchor and any variable its prefix binds stay real bindings for the
/// operators after `SEARCH` (ADR 0121). The prefix therefore runs twice: once in
/// [`resolve_bound_anchor`] to find the vector, and once here under the same authorization to
/// bind its rows. Index-backed prefix scans are seeded by the generic dispatch, as in the
/// resolution pass.
fn rewrite_bound_anchor_plan(
    plan: &PhysicalPlan,
    query: &[u8],
    anchor: &str,
) -> Result<PhysicalPlan, RouterError> {
    let mut ops = flatten_cartesian_products(plan.ops().to_vec());
    if !ops.iter().any(|op| matches!(op, PlanOp::Search { .. })) {
        return Err(RouterError::InvalidArgument(
            "SEARCH op missing while rewriting its anchor".into(),
        ));
    }
    for op in &mut ops {
        match op {
            PlanOp::NodeScan {
                variable,
                property_projection: Some(projection),
                ..
            }
            | PlanOp::IndexScan {
                variable,
                property_projection: Some(projection),
                ..
            } if variable.as_ref() == anchor => {
                let kept: Vec<Str> = projection
                    .iter()
                    .filter(|property| property.as_ref() != "embedding")
                    .cloned()
                    .collect();
                *projection = Arc::from(kept);
            }
            PlanOp::Search {
                provider: SearchProviderPlan::VectorIndex { query: source, .. },
                ..
            } if matches!(
                &source.kind,
                ExprKind::PropertyAccess { property, .. } if property == "embedding"
            ) =>
            {
                *source =
                    leaph_gql::ast::Expr::new(ExprKind::Literal(Value::Bytes(query.to_vec())));
            }
            _ => {}
        }
    }
    Ok(PhysicalPlan::from_parts(
        ops,
        plan.diagnostics().clone(),
        plan.annotations().clone(),
    ))
}

/// Context for resolving a MATCH-bound anchor before the vector search.
struct BoundAnchorContext<'a> {
    plan: &'a PhysicalPlan,
    search_binding: &'a str,
    graph_id: GraphId,
    params_blob: &'a [u8],
    params: &'a BTreeMap<String, Value>,
    mode: GqlExecutionMode,
    stats: &'a RouterGraphStats,
    store: &'a RouterStore,
    caller: candid::Principal,
}

/// Executes the prefix that binds `anchor` and returns its encoded element id.
///
/// The supported shape is a single leading scan/filter chain for the anchor followed by the
/// searched binding's scan; the search itself is not part of the prefix. Graph execution applies
/// the caller's normal row authorization, so an anchor the caller cannot read never reaches the
/// vector lookup.
async fn resolve_bound_anchor(
    ctx: BoundAnchorContext<'_>,
    anchor: &str,
) -> Result<VectorSubject, RouterError> {
    let search_idx = ctx
        .plan
        .ops()
        .iter()
        .position(|op| matches!(op, PlanOp::Search { binding, .. } if binding.as_ref() == ctx.search_binding))
        .ok_or_else(|| {
            RouterError::InvalidArgument("SEARCH op missing while resolving its anchor".into())
        })?;
    let search_scan_idx = ctx.plan.ops()[..search_idx]
        .iter()
        .rposition(|op| {
            matches!(
                op,
                PlanOp::NodeScan { variable, .. } | PlanOp::IndexScan { variable, .. }
                    if variable.as_ref() == ctx.search_binding
            )
        })
        .ok_or_else(|| {
            RouterError::InvalidArgument(
                "SEARCH anchor resolution requires a preceding scan of the searched binding".into(),
            )
        })?;
    let mut prefix_ops = ctx.plan.ops()[..search_scan_idx].to_vec();
    for op in &mut prefix_ops {
        match op {
            PlanOp::NodeScan {
                variable,
                property_projection,
                ..
            }
            | PlanOp::IndexScan {
                variable,
                property_projection,
                ..
            } if variable.as_ref() == anchor => {
                // `embedding` is a virtual vector-index field, not a Graph property; the prefix
                // hydrates the full record so requested anchor properties are readable.
                *property_projection = None;
            }
            _ => {}
        }
    }
    let anchor_expr = leaph_gql::ast::Expr::new(ExprKind::Variable(anchor.to_string()));
    let element_id_expr = leaph_gql::ast::Expr::new(ExprKind::ElementId(Box::new(anchor_expr)));
    let columns = vec![ProjectColumn {
        expr: element_id_expr,
        alias: Some(Str::from("anchor_id")),
    }];
    prefix_ops.push(PlanOp::Project {
        columns,
        distinct: false,
    });
    let prefix_plan = PhysicalPlan::from_ops(prefix_ops);
    let prefix_blob =
        leaph_gql_planner::wire::encode_block_plans(std::slice::from_ref(&prefix_plan), false)
            .map_err(|e| RouterError::InvalidArgument(e.to_string()))?;
    let result = crate::gql::dispatch_plan_blob_with_search(
        crate::gql::DispatchRequest {
            graph_id: ctx.graph_id,
            plan_blob: &prefix_blob,
            plans: std::slice::from_ref(&prefix_plan),
            pmap: ctx.params,
            params: ctx.params_blob,
            mode: ctx.mode,
            client_mutation_key: None,
            stats: ctx.stats,
            preflight: None,
            page: None,
        },
        None,
        ctx.caller,
    )
    .await?;
    let rows_blob = result.rows_blob.ok_or_else(|| {
        RouterError::InvalidArgument("SEARCH anchor resolution returned no rows".into())
    })?;
    let rows = decode_rows_blob(&rows_blob)
        .map_err(|e| RouterError::InvalidArgument(format!("decode anchor rows: {e}")))?;
    if rows.rows.len() != 1 {
        return Err(RouterError::InvalidArgument(format!(
            "SEARCH anchor resolution must match exactly one anchor, got {}",
            rows.rows.len()
        )));
    }
    let row = &rows.rows[0];
    let element_id = row
        .columns
        .iter()
        .find(|(alias, _)| alias == "anchor_id")
        .map(|(_, value)| anchor_element_id(value))
        .transpose()?;
    let encoded = element_id.ok_or_else(|| {
        RouterError::InvalidArgument("SEARCH anchor resolution returned no element id".into())
    })?;
    let encoded: [u8; 8] = encoded.try_into().map_err(|bytes: Vec<u8>| {
        RouterError::InvalidArgument(format!(
            "SEARCH anchor resolution expected an 8-byte element id, got {} bytes",
            bytes.len()
        ))
    })?;
    let key = ctx.store.graph_element_id_encoding_key(ctx.graph_id)?;
    let global = decode_global_vertex_id(&key, EncodedVertexId(encoded));
    Ok(VectorSubject::Vertex {
        shard_id: global.shard_id,
        vertex_id: global.local_vertex_id.raw(),
    })
}

fn anchor_element_id(value: &GqlWireValue) -> Result<Vec<u8>, RouterError> {
    match value {
        GqlWireValue::Path(elements) => match elements.first() {
            Some(GqlWirePathElement::Vertex(id)) => Ok(id.clone()),
            _ => Err(RouterError::InvalidArgument(
                "SEARCH anchor resolution expected a vertex element id".into(),
            )),
        },
        GqlWireValue::Bytes(bytes) => Ok(bytes.clone()),
        _ => Err(RouterError::InvalidArgument(
            "SEARCH anchor resolution expected a path or bytes element id".into(),
        )),
    }
}

/// Recognizes `$anchor.embedding`, where the parameter value is the 8-byte encoded vertex id.
fn resolve_anchor_subject(
    expr: &leaph_gql::ast::Expr,
    params: &BTreeMap<String, Value>,
    graph_id: GraphId,
    store: &RouterStore,
) -> Result<Option<VectorSubject>, RouterError> {
    let ExprKind::PropertyAccess {
        expr: base,
        property,
    } = &expr.kind
    else {
        return Ok(None);
    };
    if property != "embedding" {
        return Ok(None);
    }
    let ExprKind::Parameter(name) = &base.kind else {
        return Err(RouterError::InvalidArgument(
            "SEARCH FOR anchor.embedding requires a parameter anchor".into(),
        ));
    };
    let key = name.strip_prefix('$').unwrap_or(name.as_str());
    let value = params.get(key).ok_or_else(|| {
        RouterError::InvalidArgument(format!("missing parameter ${name} for anchor.embedding"))
    })?;
    let Value::Bytes(bytes) = value else {
        return Err(RouterError::InvalidArgument(
            "SEARCH FOR $anchor.embedding expects a bytes anchor parameter".into(),
        ));
    };
    let encoded: [u8; 8] = bytes.as_slice().try_into().map_err(|_| {
        RouterError::InvalidArgument(format!(
            "SEARCH FOR $anchor.embedding expects an 8-byte encoded vertex id, got {} bytes",
            bytes.len()
        ))
    })?;
    let key = store.graph_element_id_encoding_key(graph_id)?;
    let global = decode_global_vertex_id(&key, EncodedVertexId(encoded));
    Ok(Some(VectorSubject::Vertex {
        shard_id: global.shard_id,
        vertex_id: global.local_vertex_id.raw(),
    }))
}

/// The value of a per-search `SEARCH` operand, which must be a literal or a parameter.
/// `clause` names the operand in the error.
fn search_operand_value(
    expr: &leaph_gql::ast::Expr,
    params: &BTreeMap<String, Value>,
    clause: &str,
) -> Result<Value, RouterError> {
    match &expr.kind {
        ExprKind::Literal(v) => Ok(v.clone()),
        ExprKind::Parameter(name) => {
            let key = name.strip_prefix('$').unwrap_or(name.as_str());
            params
                .get(key)
                .cloned()
                .ok_or_else(|| RouterError::InvalidArgument(format!("missing parameter ${name}")))
        }
        _ => Err(RouterError::InvalidArgument(format!(
            "{clause} must be a literal or parameter"
        ))),
    }
}

/// A `SEARCH FOR` literal or parameter: a vector, or a text for the index's model to embed.
#[derive(Debug, PartialEq)]
enum SearchQueryValue {
    Vector(Vec<u8>),
    Text {
        model: EmbeddingModelId,
        text: String,
    },
}

fn search_query_value(
    expr: &leaph_gql::ast::Expr,
    params: &BTreeMap<String, Value>,
    model: Option<EmbeddingModelId>,
) -> Result<SearchQueryValue, RouterError> {
    match (search_operand_value(expr, params, "SEARCH FOR")?, model) {
        (Value::Bytes(bytes), _) => Ok(SearchQueryValue::Vector(bytes)),
        (Value::Text(text), Some(model)) => Ok(SearchQueryValue::Text { model, text }),
        (Value::Text(_), None) => Err(RouterError::InvalidArgument(
            "SEARCH FOR a string needs a vector index created with OPTIONS { model: ... }".into(),
        )),
        _ => Err(RouterError::InvalidArgument(
            "SEARCH FOR must evaluate to bytes or a string".into(),
        )),
    }
}

fn resolve_limit_u32(
    expr: &leaph_gql::ast::Expr,
    params: &BTreeMap<String, Value>,
) -> Result<u32, RouterError> {
    let n: u64 = match search_operand_value(expr, params, "SEARCH LIMIT")? {
        Value::Int8(v) if v > 0 => v as u64,
        Value::Int16(v) if v > 0 => v as u64,
        Value::Int32(v) if v > 0 => v as u64,
        Value::Int64(v) if v > 0 => v as u64,
        Value::Uint8(v) if v > 0 => u64::from(v),
        Value::Uint16(v) if v > 0 => u64::from(v),
        Value::Uint32(v) if v > 0 => u64::from(v),
        Value::Uint64(v) if v > 0 => v,
        _ => {
            return Err(RouterError::InvalidArgument(
                "SEARCH LIMIT must be a positive integer".into(),
            ));
        }
    };
    if n > u64::from(u32::MAX) {
        return Err(RouterError::InvalidArgument(
            "SEARCH LIMIT exceeds u32::MAX".into(),
        ));
    }
    Ok(n as u32)
}

/// One ranked SEARCH candidate: the vertex and the value its output alias binds (the converted
/// vector score or distance, or the RRF score of a hybrid search).
#[derive(Clone, Copy, Debug, PartialEq)]
struct SearchCandidate {
    subject: VectorSubject,
    value: f64,
}

/// The vector index's hits as candidates, each distance converted to the shape the index's
/// metric exposes.
fn vector_candidates(
    hits: &[VectorSearchHit],
    metric: VectorMetric,
) -> Result<Vec<SearchCandidate>, RouterError> {
    hits.iter()
        .map(|hit| {
            let value = match metric.output_shape() {
                VectorOutputShape::Distance => {
                    metric.to_user_distance(hit.distance).ok_or_else(|| {
                        RouterError::InvalidArgument(
                            "SEARCH distance conversion produced a non-finite value".into(),
                        )
                    })?
                }
                VectorOutputShape::Score => {
                    metric.to_user_score(hit.distance).ok_or_else(|| {
                        RouterError::InvalidArgument(
                            "SEARCH score conversion produced a non-finite value".into(),
                        )
                    })?
                }
            };
            Ok(SearchCandidate {
                subject: hit.subject,
                value: f64::from(value),
            })
        })
        .collect()
}

fn build_search_seeds(
    binding: &str,
    alias: &str,
    required_label_ids: &[VertexLabelId],
    candidates: &[SearchCandidate],
) -> Result<BTreeMap<ShardId, SeedRelationWire>, RouterError> {
    let mut by_shard: BTreeMap<ShardId, Vec<SeedRowWire>> = BTreeMap::new();
    let mut seen: std::collections::HashSet<(ShardId, u32)> = std::collections::HashSet::new();
    for candidate in candidates {
        let VectorSubject::Vertex {
            shard_id,
            vertex_id,
        } = candidate.subject;
        // ADR 0034: a single vector search must not return the same subject twice.
        // Fail closed so both the leading seed path and the non-leading resolved path share
        // the same defense contract.
        if !seen.insert((shard_id, vertex_id)) {
            return Err(RouterError::InvalidArgument(format!(
                "duplicate vector search hit for shard {shard_id} vertex {vertex_id}"
            )));
        }
        let row = SeedRowWire {
            vertex_bindings: vec![SeedVertexBinding {
                variable: binding.to_string(),
                local_vertex_id: vertex_id,
                required_vertex_label_ids: required_label_ids.iter().map(|l| l.raw()).collect(),
            }],
            float64_bindings: vec![SeedFloat64Binding {
                variable: alias.to_string(),
                value: candidate.value,
            }],
        };
        by_shard.entry(shard_id).or_default().push(row);
    }
    Ok(by_shard
        .into_iter()
        .map(|(shard_id, rows)| {
            let relation = SeedRelationWire {
                entries: Vec::new(),
                rows,
                complete_prefix_rows: false,
            };
            (shard_id, relation)
        })
        .collect())
}

fn build_resolved_search_wires(
    binding: &str,
    alias: &str,
    candidates: &[SearchCandidate],
    graph_id: GraphId,
    store: &RouterStore,
) -> Result<BTreeMap<ShardId, ResolvedSearchWire>, RouterError> {
    let live_shards: std::collections::HashSet<ShardId> = store
        .list_live_shards_for_graph_id(graph_id)?
        .into_iter()
        .map(|entry| entry.shard_id)
        .collect();

    let mut by_shard: BTreeMap<ShardId, Vec<ResolvedSearchVertexHitWire>> = BTreeMap::new();
    let mut seen: std::collections::HashSet<(ShardId, u32)> = std::collections::HashSet::new();
    for candidate in candidates {
        let VectorSubject::Vertex {
            shard_id,
            vertex_id,
        } = candidate.subject;
        // ADR 0034: derived-index staleness contract matches the leading path — hits that
        // reference a shard no longer in the live topology are ignored rather than failing the
        // query. The remaining live-shard hits still form the global top-k relation.
        if !live_shards.contains(&shard_id) {
            continue;
        }
        if !seen.insert((shard_id, vertex_id)) {
            return Err(RouterError::InvalidArgument(format!(
                "duplicate vector search hit for shard {shard_id} vertex {vertex_id}"
            )));
        }
        by_shard
            .entry(shard_id)
            .or_default()
            .push(ResolvedSearchVertexHitWire {
                local_vertex_id: vertex_id,
                value: candidate.value,
            });
    }

    // Include every live shard, even those with no hits, so each dispatched shard receives an
    // explicit relation (possibly empty) rather than an absent field that would look like a
    // protocol violation to the graph executor.
    let mut out = BTreeMap::new();
    for shard_id in live_shards {
        let vertex_hits = by_shard.remove(&shard_id).unwrap_or_default();
        out.insert(
            shard_id,
            ResolvedSearchWire {
                binding: binding.to_string(),
                output_alias: alias.to_string(),
                vertex_hits,
            },
        );
    }
    Ok(out)
}

fn strip_search_prefix(
    plan: &PhysicalPlan,
    _shape: &SearchShape,
) -> Result<PhysicalPlan, RouterError> {
    let tail = plan.ops()[2..].to_vec();
    if tail.is_empty() {
        return Err(RouterError::InvalidArgument(
            "GQL SEARCH plan has no tail after the vector-search prefix".into(),
        ));
    }
    Ok(PhysicalPlan::from_parts(
        tail,
        plan.diagnostics().clone(),
        plan.annotations().clone(),
    ))
}

/// The stripped tail plan a SEARCH dispatches, and where its seeds came from.
///
/// Nine positional arguments - three plan views (the original, its blob and the stripped tail), the seed map, the parameter blob,
/// the mode and the store - so a call site could pass the original plan where the stripped one belongs and the tail would then be the
/// whole plan.
pub(crate) struct SearchReadPlan<'a> {
    pub(crate) graph_id: GraphId,
    pub(crate) stripped_plan_blob: &'a [u8],
    pub(crate) stripped_plan: &'a PhysicalPlan,
    pub(crate) seeds_by_shard: BTreeMap<ShardId, SeedRelationWire>,
    pub(crate) params_blob: &'a [u8],
    pub(crate) mode: GqlExecutionMode,
    pub(crate) store: &'a RouterStore,
    /// Principal that called the Router; the shard resolves `MSG_CALLER()` to it.
    pub(crate) caller: candid::Principal,
}

pub(crate) async fn dispatch_search_read_plan(
    plan: SearchReadPlan<'_>,
) -> Result<GqlQueryResult, RouterError> {
    let SearchReadPlan {
        graph_id,
        stripped_plan_blob,
        stripped_plan,
        mut seeds_by_shard,
        params_blob,
        mode,
        store,
        caller,
    } = plan;
    let shards = store.list_live_shards_for_graph_id(graph_id)?;
    if shards.is_empty() {
        return Err(RouterError::ShardNotRegistered);
    }

    let element_id_encoding_key = store.graph_element_id_encoding_key(graph_id)?.0;
    let resolved_labels =
        store.resolve_plan_labels(graph_id, std::slice::from_ref(stripped_plan))?;
    let resolved_properties =
        store.resolve_plan_properties(graph_id, std::slice::from_ref(stripped_plan))?;
    let indexed_properties = indexed_catalog::load_indexed_property_catalog(graph_id);
    let dispatch_ready = store.graph_vector_dispatch_ready(graph_id);
    let indexed_embeddings =
        vector_index_catalog::to_indexed_embedding_catalog(graph_id, dispatch_ready);

    // ADR 0169: the shards' rows are finished here, from plans whose rows can still be finished.
    let params = gleaph_gql_ic::wire::decode_gql_params_blob(params_blob)
        .map_err(|error| RouterError::InvalidArgument(error.to_string()))?;
    let read = federated_read(shards.len(), std::slice::from_ref(stripped_plan), &params)?;
    let merge_mode = read.merge_mode;
    let dispatch_plan_blob = match read.dispatch_plans.as_deref() {
        Some(plans) => leaph_gql_planner::wire::encode_block_plans(plans, false)
            .map_err(|error| RouterError::InvalidArgument(error.to_string()))?,
        None => stripped_plan_blob.to_vec(),
    };

    let mut merged = empty_execute_plan_result();
    // ADR 0034: an empty live relation (no hits, or only hits for non-live shards) must still
    // dispatch the stripped tail plan so global aggregates produce one zero row. When live hits
    // exist, keep the historical behavior of dispatching only to shards that own a hit; this avoids
    // shard-count-proportional inter-canister overhead for the common case.
    let has_live_seed = shards
        .iter()
        .any(|shard| seeds_by_shard.contains_key(&shard.shard_id));
    let mut dispatched_any = false;
    for shard in shards {
        let relation = match seeds_by_shard.remove(&shard.shard_id) {
            Some(relation) => relation,
            None if !has_live_seed => SeedRelationWire {
                entries: Vec::new(),
                rows: Vec::new(),
                complete_prefix_rows: false,
            },
            None => continue,
        };
        dispatched_any = true;
        let seed_blob = gleaph_graph_kernel::seed_wire::encode_seed_bindings(
            &SeedBindingsWire::Relation(relation),
        );
        let result = execute_plan_on_graph(
            shard.graph_canister,
            ExecutePlanArgs {
                target_shard_id: shard.shard_id,
                element_id_encoding_key,
                mutation_id: None,
                caller,
                plan_blob: dispatch_plan_blob.clone(),
                params_blob: params_blob.to_vec(),
                mode,
                seed_bindings_blob: Some(seed_blob),
                resolved_labels: Some(resolved_labels.clone()),
                resolved_properties: Some(resolved_properties.clone()),
                indexed_properties: Some(indexed_properties.clone()),
                unique_claims: None,
                constrained_properties: None,
                local_unique_claims: None,
                local_constrained_properties: None,
                indexed_embeddings: Some(indexed_embeddings.clone()),
                resolved_search_blob: None,
                vertex_columns_blob: None,
                page: None,
                walk_resume_blob: None,
                other_live_shards: None,
                walk_purpose: None,
            },
        )
        .await
        .map_err(RouterError::InvalidArgument)?;
        merge_execute_plan_result(
            &mut merged,
            result,
            merge_mode.clone(),
            mode.reply_execution(),
        )?;
    }

    debug_assert!(
        dispatched_any,
        "shards non-empty guarantees at least one dispatch"
    );
    if let Some(finish) = &read.finish {
        finish
            .apply(&mut merged, &params)
            .map_err(RouterError::InvalidArgument)?;
    }

    Ok(GqlQueryResult::from_merged(&merged))
}

// ════════════════════════════════════════════════════════════════════════════════
// ADR 0034: filtered SEARCH candidate resolution
// ════════════════════════════════════════════════════════════════════════════════

/// Resolve and collect the candidate set for a filtered SEARCH.
///
/// Steps:
/// 1. Resolve the property name to a property id and verify an active vertex property index for
///    the exact `(label_id, property_id)` tuple.
/// 2. Resolve the literal/parameter value and encode it with the shared property-index key encoder.
/// 3. Validate each encoded key size against `MAX_INDEX_VALUE_KEY_BYTES`.
/// 4. For equality filters, page through the equality bucket or server-side intersection. For a
///    numeric range filter, page through the finite encoded interval. In all cases stop at the
///    4097th distinct label-qualified `(shard_id, vertex_id)` subject and return an explicit error.
async fn resolve_filtered_candidates(
    graph_id: GraphId,
    store: &RouterStore,
    label_id: VertexLabelId,
    binding: &str,
    filter: &SearchFilter,
    params: &BTreeMap<String, Value>,
) -> Result<Vec<VectorSubject>, RouterError> {
    match filter {
        SearchFilter::Equality(arms) => {
            resolve_filtered_equality_candidates(graph_id, store, label_id, binding, arms, params)
                .await
        }
        SearchFilter::Range(ranges) => {
            resolve_filtered_range_candidates(graph_id, store, label_id, binding, ranges, params)
                .await
        }
        SearchFilter::Mixed(eq, ranges) => {
            resolve_filtered_mixed_candidates(
                graph_id, store, label_id, binding, eq, ranges, params,
            )
            .await
        }
        SearchFilter::Disjunction(arms) => {
            resolve_filtered_disjunction_candidates(
                graph_id, store, label_id, binding, arms, params,
            )
            .await
        }
    }
}

/// ADR 0034: resolve one to eight equality arms combined with one one- or two-sided numeric range
/// arm on a distinct property. Every equality property and the range property require active vertex
/// property indexes for the same proved label; equality values are encoded with the shared
/// property-index key encoder through `resolve_equality_arms` and the one or two range arms are
/// collapsed into a single finite half-open encoded interval by `resolve_filtered_range_interval`.
/// The Property Index walks the finite range and sieves each page by every equality arm
/// server-side.
async fn resolve_filtered_mixed_candidates(
    graph_id: GraphId,
    store: &RouterStore,
    label_id: VertexLabelId,
    binding: &str,
    arms: &[SearchFilterArm],
    ranges: &[SearchFilterRange],
    params: &BTreeMap<String, Value>,
) -> Result<Vec<VectorSubject>, RouterError> {
    let equal_specs = resolve_equality_arms(graph_id, store, label_id, binding, arms, params)?;

    let (range_property_id, range_physical_index_id, low, high) =
        match resolve_filtered_range_interval(graph_id, store, label_id, binding, ranges, params)? {
            Some(interval) => interval,
            None => {
                return Ok(Vec::new());
            }
        };

    collect_bounded_candidates_range_intersection(
        graph_id,
        store,
        RangeIntersectionQuery {
            label_id,
            range_property_id,
            range_physical_index_id,
            low,
            high,
            equal_specs,
        },
    )
    .await
}

/// The range-intersection predicate a filtered SEARCH resolves into candidates.
///
/// Eight positional arguments - three distinct id newtypes, two `Vec<u8>` bounds and a spec list - so a call site could pass `low`
/// where `high` belongs and the range would be inverted.
pub(crate) struct RangeIntersectionQuery {
    pub(crate) label_id: VertexLabelId,
    pub(crate) range_property_id: PropertyId,
    pub(crate) range_physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId,
    pub(crate) low: Vec<u8>,
    pub(crate) high: Vec<u8>,
    pub(crate) equal_specs: Vec<IndexEqualSpec>,
}

async fn collect_bounded_candidates_range_intersection(
    graph_id: GraphId,
    store: &RouterStore,
    query: RangeIntersectionQuery,
) -> Result<Vec<VectorSubject>, RouterError> {
    let RangeIntersectionQuery {
        label_id,
        range_property_id,
        range_physical_index_id,
        low,
        high,
        equal_specs,
    } = query;
    collect_bounded_candidates_for_label(graph_id, store, label_id, |client, after| {
        let equal_specs = equal_specs.clone();
        let req = LookupRangeIntersectionPageForLabelRequest {
            range_physical_index_id,
            range_property_id: range_property_id.raw(),
            low: low.clone(),
            high: high.clone(),
            equal_specs,
            vertex_label_id: u32::from(label_id.raw()),
            after,
            limit: VECTOR_FILTER_PAGE_LIMIT,
        };
        async move { client.lookup_range_intersection_page_for_label(req).await }
    })
    .await
}

async fn resolve_filtered_equality_candidates(
    graph_id: GraphId,
    store: &RouterStore,
    label_id: VertexLabelId,
    binding: &str,
    arms: &[SearchFilterArm],
    params: &BTreeMap<String, Value>,
) -> Result<Vec<VectorSubject>, RouterError> {
    let equal_specs = resolve_equality_arms(graph_id, store, label_id, binding, arms, params)?;

    match equal_specs.len() {
        1 => {
            let spec = equal_specs.into_iter().next().unwrap();
            collect_bounded_candidates_equal(
                graph_id,
                store,
                label_id,
                PropertyId::from_raw(spec.property_id),
                spec.physical_index_id,
                spec.value,
            )
            .await
        }
        n if (2..=MAX_EQUALITY_INTERSECTION_ARMS).contains(&n) => {
            collect_bounded_candidates_intersection(graph_id, store, label_id, equal_specs).await
        }
        _ => Err(RouterError::InvalidArgument(format!(
            "SEARCH ... WHERE supports one to {MAX_EQUALITY_INTERSECTION_ARMS} equality conjuncts"
        ))),
    }
}

/// ADR 0034: resolve any same-binding comparison disjunction (pure equality, pure range, or
/// heterogeneous equality/range) as a bounded union of Property Index sources. Every arm is
/// resolved and validated before the first lookup so that a missing index, unknown property,
/// non-numeric range value, or oversized key fails closed with no index calls.
async fn resolve_filtered_disjunction_candidates(
    graph_id: GraphId,
    store: &RouterStore,
    label_id: VertexLabelId,
    binding: &str,
    arms: &[SearchFilterDisjunctionArm],
    params: &BTreeMap<String, Value>,
) -> Result<Vec<VectorSubject>, RouterError> {
    if arms.is_empty() {
        return Ok(Vec::new());
    }
    if arms.len() > MAX_SEARCH_FILTER_DISJUNCTION_ARMS {
        return Err(RouterError::InvalidArgument(format!(
            "SEARCH ... WHERE disjunction supports at most {MAX_SEARCH_FILTER_DISJUNCTION_ARMS} OR-connected arms in this slice"
        )));
    }

    let sources = resolve_search_filter_disjunction_sources(
        graph_id, store, label_id, binding, arms, params,
    )?;
    if sources.is_empty() {
        return Ok(Vec::new());
    }

    let targets = store
        .graph_index_lookup_targets(graph_id)
        .map_err(|e| RouterError::InvalidArgument(e.to_string()))?;
    collect_bounded_candidates_union_inner(
        targets.into_iter().map(RouterIndexClient::new),
        label_id,
        sources,
    )
    .await
}

/// Resolve every disjunction arm to its normalized `CandidateUnionSource` form. All property ids,
/// active-index coverage, parameter values, encoded equality keys, numeric range intervals, and key
/// sizes are validated before any source is emitted, preserving the preflight invariant.
fn resolve_search_filter_disjunction_sources(
    graph_id: GraphId,
    store: &RouterStore,
    label_id: VertexLabelId,
    binding: &str,
    arms: &[SearchFilterDisjunctionArm],
    params: &BTreeMap<String, Value>,
) -> Result<Vec<CandidateUnionSource>, RouterError> {
    let mut equality_sources: Vec<(
        PropertyId,
        gleaph_graph_kernel::index::PhysicalIndexId,
        Vec<u8>,
    )> = Vec::new();
    let mut range_by_property: BTreeMap<
        u32,
        (
            PropertyId,
            gleaph_graph_kernel::index::PhysicalIndexId,
            Vec<(Vec<u8>, Vec<u8>)>,
        ),
    > = BTreeMap::new();

    for arm in arms {
        match arm {
            SearchFilterDisjunctionArm::Equality(arm) => {
                let property_id =
                    resolve_search_property_id(graph_id, store, binding, &arm.property_name)?;
                let physical_index_id = indexed_catalog::active_vertex_physical_index(
                    graph_id,
                    Some(label_id),
                    property_id,
                )
                .map_err(|_| RouterError::InvalidArgument(format!(
                        "SEARCH ... WHERE requires an active vertex property index for label {} property {}",
                        label_id.raw(),
                        arm.property_name
                    )))?;
                let value = resolve_filter_value(&arm.value_expr, params)?;
                let encoded = encode_filter_value(&value)?;
                if encoded.len() > MAX_INDEX_VALUE_KEY_BYTES {
                    return Err(RouterError::InvalidArgument(format!(
                        "SEARCH ... WHERE value exceeds maximum index key size of {MAX_INDEX_VALUE_KEY_BYTES} bytes"
                    )));
                }
                if !equality_sources
                    .iter()
                    .any(|(p, _, v)| p.raw() == property_id.raw() && v == &encoded)
                {
                    equality_sources.push((property_id, physical_index_id, encoded));
                }
            }
            SearchFilterDisjunctionArm::Range(range) => {
                let property_id =
                    resolve_search_property_id(graph_id, store, binding, &range.property_name)?;
                let physical_index_id = indexed_catalog::active_vertex_physical_index(
                    graph_id,
                    Some(label_id),
                    property_id,
                )
                .map_err(|_| RouterError::InvalidArgument(format!(
                        "SEARCH ... WHERE requires an active vertex property index for label {} property {}",
                        label_id.raw(),
                        range.property_name
                    )))?;
                let value = resolve_filter_value(&range.value_expr, params)?;
                let (low, high) = leaph_gql::range_bounds(&value, range.op).map_err(|e| {
                    RouterError::InvalidArgument(format!(
                        "SEARCH ... WHERE range value is not supported: {e}"
                    ))
                })?;
                if low.len() > MAX_INDEX_VALUE_KEY_BYTES || high.len() > MAX_INDEX_VALUE_KEY_BYTES {
                    return Err(RouterError::InvalidArgument(format!(
                        "SEARCH ... WHERE range bound exceeds maximum index key size of {MAX_INDEX_VALUE_KEY_BYTES} bytes"
                    )));
                }
                let entry = range_by_property
                    .entry(property_id.raw())
                    .or_insert_with(|| (property_id, physical_index_id, Vec::new()));
                entry.2.push((low, high));
            }
        }
    }

    let mut sources: Vec<CandidateUnionSource> = Vec::new();
    for (property_id, physical_index_id, value) in equality_sources {
        sources.push(CandidateUnionSource::Equal {
            physical_index_id,
            property_id: property_id.raw(),
            value,
        });
    }
    for (property_id_raw, (_, physical_index_id, intervals)) in range_by_property {
        for (low, high) in merge_encoded_intervals(intervals) {
            sources.push(CandidateUnionSource::Range {
                physical_index_id,
                property_id: property_id_raw,
                low,
                high,
            });
        }
    }

    sources.sort();
    sources.dedup();
    Ok(sources)
}

/// Normalize a list of finite half-open encoded intervals by dropping empty intervals,
/// sorting canonically, and merging overlapping or touching intervals. This is a pure helper so
/// interval-merge semantics can be unit-tested independently from async index lookups.
fn merge_encoded_intervals(mut intervals: Vec<(Vec<u8>, Vec<u8>)>) -> Vec<(Vec<u8>, Vec<u8>)> {
    intervals.retain(|(low, high)| low.as_slice() < high.as_slice());
    intervals.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));

    let mut merged: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(intervals.len());
    for (low, high) in intervals {
        match merged.last_mut() {
            Some((_, prev_high)) if low.as_slice() <= prev_high.as_slice() => {
                if high.as_slice() > prev_high.as_slice() {
                    *prev_high = high;
                }
            }
            _ => merged.push((low, high)),
        }
    }
    merged.dedup();
    merged
}

/// Collect at most `MAX_VECTOR_SEARCH_FILTER_CANDIDATES` distinct vertex subjects from the union
/// of one or more finite half-open encoded numeric intervals for `(property_id)`. Sources are
/// normalized before this call, then forwarded to the shared union collector.
#[cfg(test)]
async fn collect_bounded_candidates_range_disjunction<L: DisjunctionLookup>(
    clients: impl IntoIterator<Item = L>,
    label_id: VertexLabelId,
    property_id: PropertyId,
    intervals: Vec<(Vec<u8>, Vec<u8>)>,
) -> Result<Vec<VectorSubject>, RouterError> {
    let merged = merge_encoded_intervals(intervals);
    let union_sources: Vec<CandidateUnionSource> = merged
        .into_iter()
        .map(|(low, high)| CandidateUnionSource::Range {
            physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId::new(u64::from(
                property_id.raw(),
            ))
            .expect("test physical id"),
            property_id: property_id.raw(),
            low,
            high,
        })
        .collect();
    collect_bounded_candidates_union_inner(clients, label_id, union_sources).await
}

/// Collect at most `MAX_VECTOR_SEARCH_FILTER_CANDIDATES` distinct vertex subjects from the union
/// of one or more finite half-open encoded numeric intervals across **one or more property ids**.
/// Intervals are grouped by property id, merged within each property, and each merged interval
/// becomes a range source on the shared union collector.
#[cfg(test)]
async fn collect_bounded_candidates_range_disjunction_multi_property<L: DisjunctionLookup>(
    clients: impl IntoIterator<Item = L>,
    label_id: VertexLabelId,
    intervals: Vec<(PropertyId, (Vec<u8>, Vec<u8>))>,
) -> Result<Vec<VectorSubject>, RouterError> {
    let mut by_property: BTreeMap<u32, Vec<(Vec<u8>, Vec<u8>)>> = BTreeMap::new();
    for (property_id, interval) in intervals {
        by_property
            .entry(property_id.raw())
            .or_default()
            .push(interval);
    }
    let union_sources: Vec<CandidateUnionSource> = by_property
        .into_iter()
        .flat_map(|(property_id_raw, intervals)| {
            let merged = merge_encoded_intervals(intervals);
            merged
                .into_iter()
                .map(move |(low, high)| CandidateUnionSource::Range {
                    physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId::new(u64::from(
                        property_id_raw,
                    ))
                    .expect("test physical id"),
                    property_id: property_id_raw,
                    low,
                    high,
                })
        })
        .collect();
    collect_bounded_candidates_union_inner(clients, label_id, union_sources).await
}

/// Shared bounded candidate union collector for equality and numeric range disjunctions.
/// Sources are walked sequentially per index target; label filtering precedes counting, global
/// subject deduplication is applied, and the 4097th distinct label-qualified subject fails explicitly.
async fn collect_bounded_candidates_union_inner<L: DisjunctionLookup>(
    clients: impl IntoIterator<Item = L>,
    label_id: VertexLabelId,
    mut sources: Vec<CandidateUnionSource>,
) -> Result<Vec<VectorSubject>, RouterError> {
    sources.sort();
    sources.dedup();

    let mut seen: std::collections::HashSet<(ShardId, u32)> = std::collections::HashSet::new();

    for client in clients {
        for source in &sources {
            let mut after: Option<PropertyPostingCursor> = None;
            loop {
                let (page, already_filtered) = match source {
                    CandidateUnionSource::Equal {
                        physical_index_id,
                        property_id,
                        value,
                    } => client
                        .lookup_equal_page_for_label(
                            *physical_index_id,
                            *property_id,
                            value.clone(),
                            u32::from(label_id.raw()),
                            after,
                            VECTOR_FILTER_PAGE_LIMIT,
                        )
                        .await
                        .map(|page| (page, true)),
                    CandidateUnionSource::Range {
                        physical_index_id,
                        property_id,
                        low,
                        high,
                    } => {
                        let range = gleaph_graph_kernel::index::PostingRangeRequest::Between {
                            low: low.clone(),
                            high: high.clone(),
                        };
                        client
                            .lookup_range_page_for_label(
                                *physical_index_id,
                                *property_id,
                                range,
                                u32::from(label_id.raw()),
                                after,
                                VECTOR_FILTER_PAGE_LIMIT,
                            )
                            .await
                            .map(|page| (page, true))
                    }
                }
                .map_err(|e| {
                    RouterError::InvalidArgument(format!("property-index lookup failed: {e}"))
                })?;

                let label_hits = if already_filtered {
                    page.hits
                } else {
                    client
                        .filter_hits_by_label(u32::from(label_id.raw()), page.hits)
                        .await
                        .map_err(|e| {
                            RouterError::InvalidArgument(format!(
                                "property-index label filter failed: {e}"
                            ))
                        })?
                };

                for hit in label_hits {
                    if !seen.insert((hit.shard_id, hit.vertex_id)) {
                        continue;
                    }
                    if seen.len() > MAX_VECTOR_SEARCH_FILTER_CANDIDATES {
                        return Err(RouterError::InvalidArgument(format!(
                            "SEARCH ... WHERE filter produced more than {MAX_VECTOR_SEARCH_FILTER_CANDIDATES} candidates"
                        )));
                    }
                }

                if page.done {
                    break;
                }
                after = page.next;
            }
        }
    }

    Ok(seen
        .into_iter()
        .map(|(shard_id, vertex_id)| VectorSubject::Vertex {
            shard_id,
            vertex_id,
        })
        .collect())
}

/// Resolve property id, active-index proof, value encoding, and key-size validation for every
/// equality arm. Shared between pure equality and mixed equality-plus-range filter paths so both
/// enforce identical diagnostics.
fn resolve_equality_arms(
    graph_id: GraphId,
    store: &RouterStore,
    label_id: VertexLabelId,
    binding: &str,
    arms: &[SearchFilterArm],
    params: &BTreeMap<String, Value>,
) -> Result<Vec<IndexEqualSpec>, RouterError> {
    let mut equal_specs = Vec::with_capacity(arms.len());
    for arm in arms {
        let property_id = resolve_search_property_id(graph_id, store, binding, &arm.property_name)?;
        let physical_index_id = indexed_catalog::active_vertex_physical_index(
            graph_id,
            Some(label_id),
            property_id,
        )
        .map_err(|_| {
            RouterError::InvalidArgument(format!(
                "SEARCH ... WHERE requires one active vertex property index for label {} property {}",
                label_id.raw(),
                arm.property_name
            ))
        })?;
        let value = resolve_filter_value(&arm.value_expr, params)?;
        let encoded = encode_filter_value(&value)?;
        if encoded.len() > MAX_INDEX_VALUE_KEY_BYTES {
            return Err(RouterError::InvalidArgument(format!(
                "SEARCH ... WHERE value exceeds maximum index key size of {MAX_INDEX_VALUE_KEY_BYTES} bytes"
            )));
        }
        equal_specs.push(IndexEqualSpec::vertex(
            physical_index_id,
            property_id.raw(),
            encoded,
        ));
    }
    Ok(equal_specs)
}

/// Resolve the property, coverage, and encoded half-open interval for a range SEARCH filter.
/// Returns `Ok(None)` when the interval is empty or contradictory, so the caller can apply the
/// empty-candidate dispatch contract without touching the Property Index. Returns `Ok(Some)` with
/// the validated bounds when the interval is non-empty.
fn resolve_filtered_range_interval(
    graph_id: GraphId,
    store: &RouterStore,
    label_id: VertexLabelId,
    binding: &str,
    ranges: &[SearchFilterRange],
    params: &BTreeMap<String, Value>,
) -> Result<
    Option<(
        PropertyId,
        gleaph_graph_kernel::index::PhysicalIndexId,
        Vec<u8>,
        Vec<u8>,
    )>,
    RouterError,
> {
    if ranges.is_empty() {
        return Err(RouterError::InvalidArgument(
            "SEARCH ... WHERE range filter is empty".into(),
        ));
    }
    // All range arms share the same property in accepted shapes (two-sided) or a single arm.
    let property_id =
        resolve_search_property_id(graph_id, store, binding, &ranges[0].property_name)?;
    let physical_index_id = indexed_catalog::active_vertex_physical_index(
        graph_id,
        Some(label_id),
        property_id,
    )
    .map_err(|_| {
        RouterError::InvalidArgument(format!(
            "SEARCH ... WHERE requires one active vertex property index for label {} property {}",
            label_id.raw(),
            ranges[0].property_name
        ))
    })?;

    let mut final_low: Option<Vec<u8>> = None;
    let mut final_high: Option<Vec<u8>> = None;
    for range in ranges {
        let value = resolve_filter_value(&range.value_expr, params)?;
        let (low, high) = leaph_gql::range_bounds(&value, range.op).map_err(|e| {
            RouterError::InvalidArgument(format!(
                "SEARCH ... WHERE range value is not supported: {e}"
            ))
        })?;
        if low.len() > MAX_INDEX_VALUE_KEY_BYTES || high.len() > MAX_INDEX_VALUE_KEY_BYTES {
            return Err(RouterError::InvalidArgument(format!(
                "SEARCH ... WHERE range bound exceeds maximum index key size of {MAX_INDEX_VALUE_KEY_BYTES} bytes"
            )));
        }
        final_low = Some(match final_low {
            Some(prev) => std::cmp::max(prev, low),
            None => low,
        });
        final_high = Some(match final_high {
            Some(prev) => std::cmp::min(prev, high),
            None => high,
        });
    }

    let low = final_low.unwrap();
    let high = final_high.unwrap();
    if low >= high {
        Ok(None)
    } else {
        Ok(Some((property_id, physical_index_id, low, high)))
    }
}

async fn resolve_filtered_range_candidates(
    graph_id: GraphId,
    store: &RouterStore,
    label_id: VertexLabelId,
    binding: &str,
    ranges: &[SearchFilterRange],
    params: &BTreeMap<String, Value>,
) -> Result<Vec<VectorSubject>, RouterError> {
    match resolve_filtered_range_interval(graph_id, store, label_id, binding, ranges, params)? {
        Some((property_id, physical_index_id, low, high)) => {
            collect_bounded_candidates_range(
                graph_id,
                store,
                label_id,
                property_id,
                physical_index_id,
                low,
                high,
            )
            .await
        }
        None => {
            // Contradictory or empty numeric interval: the candidate set is empty without touching
            // the Property Index, but the dispatch contract still runs the prefix/aggregate path.
            Ok(Vec::new())
        }
    }
}

fn resolve_search_property_id(
    graph_id: GraphId,
    store: &RouterStore,
    binding: &str,
    property_name: &str,
) -> Result<PropertyId, RouterError> {
    store
        .lookup_property_id(graph_id, property_name)
        .map_err(|e| {
            RouterError::InvalidArgument(format!(
                "SEARCH ... WHERE binding `{binding}` property `{property_name}`: {e}"
            ))
        })
}

fn resolve_filter_value(
    expr: &leaph_gql::ast::Expr,
    params: &BTreeMap<String, Value>,
) -> Result<Value, RouterError> {
    match &expr.kind {
        ExprKind::Literal(v) => Ok(v.clone()),
        ExprKind::Parameter(name) => {
            let key = name.strip_prefix('$').unwrap_or(name.as_str());
            params
                .get(key)
                .ok_or_else(|| RouterError::InvalidArgument(format!("missing parameter ${name}")))
                .cloned()
        }
        _ => Err(RouterError::InvalidArgument(
            "SEARCH ... WHERE value must be a literal or parameter".into(),
        )),
    }
}

fn encode_filter_value(value: &Value) -> Result<Vec<u8>, RouterError> {
    if matches!(value, Value::Null) {
        return Err(RouterError::InvalidArgument(
            "SEARCH ... WHERE value must not be NULL".into(),
        ));
    }
    let Some(bytes) = value_to_index_key_bytes(value).map_err(|e| {
        RouterError::InvalidArgument(format!(
            "SEARCH ... WHERE value is not supported by property index keys: {e}"
        ))
    })?
    else {
        return Err(RouterError::InvalidArgument(
            "SEARCH ... WHERE value must not be NULL".into(),
        ));
    };
    Ok(bytes)
}

const VECTOR_FILTER_PAGE_LIMIT: u32 = 10_000;

/// Collect at most `MAX_VECTOR_SEARCH_FILTER_CANDIDATES` distinct vertex subjects from the Property
/// Index equality bucket for `(property_id, encoded_value)`. Stops at the first page that would
/// exceed the bound and returns an explicit `InvalidArgument` error without materializing the
/// remaining postings.
async fn collect_bounded_candidates_equal(
    graph_id: GraphId,
    store: &RouterStore,
    label_id: VertexLabelId,
    property_id: PropertyId,
    physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId,
    encoded_value: Vec<u8>,
) -> Result<Vec<VectorSubject>, RouterError> {
    collect_bounded_candidates_for_label(graph_id, store, label_id, |client, after| {
        let value = encoded_value.clone();
        async move {
            client
                .lookup_equal_page_for_label(
                    gleaph_graph_kernel::index::LookupEqualPageForLabelRequest {
                        physical_index_id,
                        property_id: property_id.raw(),
                        value,
                        vertex_label_id: u32::from(label_id.raw()),
                        after,
                        limit: VECTOR_FILTER_PAGE_LIMIT,
                    },
                )
                .await
        }
    })
    .await
}

/// Collect at most `MAX_VECTOR_SEARCH_FILTER_CANDIDATES` distinct vertex subjects from the
/// server-side equality intersection of two `(property_id, encoded_value)` arms. Stops at the
/// first page that would exceed the bound and returns an explicit error.
async fn collect_bounded_candidates_intersection(
    graph_id: GraphId,
    store: &RouterStore,
    label_id: VertexLabelId,
    specs: Vec<IndexEqualSpec>,
) -> Result<Vec<VectorSubject>, RouterError> {
    collect_bounded_candidates_for_label(graph_id, store, label_id, |client, after| {
        let value = specs.clone();
        async move {
            client
                .lookup_intersection_page_for_label(LookupIntersectionPageForLabelRequest {
                    specs: value.clone(),
                    vertex_label_id: u32::from(label_id.raw()),
                    after,
                    limit: VECTOR_FILTER_PAGE_LIMIT,
                })
                .await
        }
    })
    .await
}

/// Collect at most `MAX_VECTOR_SEARCH_FILTER_CANDIDATES` distinct vertex subjects from a finite
/// half-open encoded numeric range for `(property_id, low, high)`. Stops at the first page that
/// would exceed the bound and returns an explicit error.
async fn collect_bounded_candidates_range(
    graph_id: GraphId,
    store: &RouterStore,
    label_id: VertexLabelId,
    property_id: PropertyId,
    physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId,
    low: Vec<u8>,
    high: Vec<u8>,
) -> Result<Vec<VectorSubject>, RouterError> {
    collect_bounded_candidates_for_label(graph_id, store, label_id, |client, after| {
        let range = gleaph_graph_kernel::index::PostingRangeRequest::Between {
            low: low.clone(),
            high: high.clone(),
        };
        async move {
            client
                .lookup_range_page_for_label(
                    gleaph_graph_kernel::index::LookupRangePageForLabelRequest {
                        physical_index_id,
                        property_id: property_id.raw(),
                        range,
                        vertex_label_id: u32::from(label_id.raw()),
                        after,
                        limit: VECTOR_FILTER_PAGE_LIMIT,
                    },
                )
                .await
        }
    })
    .await
}

/// Trait for the index operations used by the equality-disjunction and range-disjunction
/// collectors. Production uses `RouterIndexClient`; tests inject a mock to verify paging,
/// deduplication, merging, and bounds without canister calls.
trait DisjunctionLookup: Clone {
    async fn lookup_equal_page(
        &self,
        physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId,
        property_id: u32,
        value: Vec<u8>,
        after: Option<PropertyPostingCursor>,
        limit: u32,
    ) -> Result<PostingHitPage, String>;

    async fn lookup_equal_page_for_label(
        &self,
        physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId,
        property_id: u32,
        value: Vec<u8>,
        vertex_label_id: u32,
        after: Option<PropertyPostingCursor>,
        limit: u32,
    ) -> Result<PostingHitPage, String> {
        let mut page = self
            .lookup_equal_page(physical_index_id, property_id, value, after, limit)
            .await?;
        page.hits = self
            .filter_hits_by_label(vertex_label_id, page.hits)
            .await?;
        Ok(page)
    }

    async fn lookup_range_page(
        &self,
        physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId,
        property_id: u32,
        range: gleaph_graph_kernel::index::PostingRangeRequest,
        after: Option<PropertyPostingCursor>,
        limit: u32,
    ) -> Result<PostingHitPage, String>;

    async fn lookup_range_page_for_label(
        &self,
        physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId,
        property_id: u32,
        range: gleaph_graph_kernel::index::PostingRangeRequest,
        vertex_label_id: u32,
        after: Option<PropertyPostingCursor>,
        limit: u32,
    ) -> Result<PostingHitPage, String> {
        let mut page = self
            .lookup_range_page(physical_index_id, property_id, range, after, limit)
            .await?;
        page.hits = self
            .filter_hits_by_label(vertex_label_id, page.hits)
            .await?;
        Ok(page)
    }

    async fn filter_hits_by_label(
        &self,
        vertex_label_id: u32,
        hits: Vec<PostingHit>,
    ) -> Result<Vec<PostingHit>, String>;
}

impl DisjunctionLookup for RouterIndexClient {
    async fn lookup_equal_page(
        &self,
        physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId,
        property_id: u32,
        value: Vec<u8>,
        after: Option<PropertyPostingCursor>,
        limit: u32,
    ) -> Result<PostingHitPage, String> {
        self.lookup_equal_page(LookupEqualPageRequest {
            physical_index_id,
            property_id,
            value,
            after,
            limit,
        })
        .await
    }

    async fn lookup_equal_page_for_label(
        &self,
        physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId,
        property_id: u32,
        value: Vec<u8>,
        vertex_label_id: u32,
        after: Option<PropertyPostingCursor>,
        limit: u32,
    ) -> Result<PostingHitPage, String> {
        self.lookup_equal_page_for_label(
            gleaph_graph_kernel::index::LookupEqualPageForLabelRequest {
                physical_index_id,
                property_id,
                value,
                vertex_label_id,
                after,
                limit,
            },
        )
        .await
    }

    async fn lookup_range_page(
        &self,
        physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId,
        property_id: u32,
        range: gleaph_graph_kernel::index::PostingRangeRequest,
        after: Option<PropertyPostingCursor>,
        limit: u32,
    ) -> Result<PostingHitPage, String> {
        self.lookup_range_page(gleaph_graph_kernel::index::LookupRangePageRequest {
            physical_index_id,
            property_id,
            range,
            after,
            limit,
        })
        .await
    }

    async fn lookup_range_page_for_label(
        &self,
        physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId,
        property_id: u32,
        range: gleaph_graph_kernel::index::PostingRangeRequest,
        vertex_label_id: u32,
        after: Option<PropertyPostingCursor>,
        limit: u32,
    ) -> Result<PostingHitPage, String> {
        self.lookup_range_page_for_label(
            gleaph_graph_kernel::index::LookupRangePageForLabelRequest {
                physical_index_id,
                property_id,
                range,
                vertex_label_id,
                after,
                limit,
            },
        )
        .await
    }

    async fn filter_hits_by_label(
        &self,
        vertex_label_id: u32,
        hits: Vec<PostingHit>,
    ) -> Result<Vec<PostingHit>, String> {
        self.filter_hits_by_label(vertex_label_id, hits).await
    }
}

/// One source in a bounded union of Property Index postings for `SEARCH ... WHERE` disjunctions.
/// The Router owns this enum so equality and range disjunctions share a single candidate
/// accumulation loop, preserving identical paging, label filtering, deduplication, and candidate-cap
/// behavior.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum CandidateUnionSource {
    Equal {
        physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId,
        property_id: u32,
        value: Vec<u8>,
    },
    Range {
        physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId,
        property_id: u32,
        low: Vec<u8>,
        high: Vec<u8>,
    },
}

/// Collect at most `MAX_VECTOR_SEARCH_FILTER_CANDIDATES` distinct vertex subjects from the union of
/// several Property Index sources. Each source is either an equality bucket or a finite half-open
/// encoded range interval; sources are walked sequentially per index target, so each page fetch,
/// label-filter, and merge step preserves the existing per-page work bound and stops as soon as the
/// 4097th distinct label-qualified subject is observed. Sources are normalized before lookup so
/// identical equality values and merged range intervals are walked once.
#[cfg(test)]
async fn collect_bounded_candidates_equal_disjunction<L: DisjunctionLookup>(
    clients: impl IntoIterator<Item = L>,
    label_id: VertexLabelId,
    sources: Vec<(PropertyId, Vec<u8>)>,
) -> Result<Vec<VectorSubject>, RouterError> {
    let union_sources: Vec<CandidateUnionSource> = sources
        .into_iter()
        .map(|(property_id, value)| CandidateUnionSource::Equal {
            // Test-only compatibility helper: production resolution always obtains this exact
            // namespace from the Router catalog before constructing a union source.
            physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId::new(u64::from(
                property_id.raw(),
            ))
            .expect("test physical id"),
            property_id: property_id.raw(),
            value,
        })
        .collect();
    collect_bounded_candidates_union_inner(clients, label_id, union_sources).await
}

async fn collect_bounded_candidates_for_label<F, Fut>(
    graph_id: GraphId,
    store: &RouterStore,
    label_id: VertexLabelId,
    fetch_page: F,
) -> Result<Vec<VectorSubject>, RouterError>
where
    F: FnMut(RouterIndexClient, Option<PropertyPostingCursor>) -> Fut,
    Fut: Future<Output = Result<PostingHitPage, String>>,
{
    collect_bounded_candidates_inner(
        graph_id,
        store,
        label_id,
        fetch_page,
        |_client, _label_id, hits| async move { Ok(hits) },
    )
    .await
}

async fn collect_bounded_candidates_inner<F, Fut, L, Lfut>(
    graph_id: GraphId,
    store: &RouterStore,
    label_id: VertexLabelId,
    mut fetch_page: F,
    mut filter_hits: L,
) -> Result<Vec<VectorSubject>, RouterError>
where
    F: FnMut(RouterIndexClient, Option<PropertyPostingCursor>) -> Fut,
    Fut: Future<Output = Result<PostingHitPage, String>>,
    L: FnMut(RouterIndexClient, u32, Vec<PostingHit>) -> Lfut,
    Lfut: Future<Output = Result<Vec<PostingHit>, String>>,
{
    let targets = store
        .graph_index_lookup_targets(graph_id)
        .map_err(|e| RouterError::InvalidArgument(e.to_string()))?;
    if targets.is_empty() {
        return Err(RouterError::InvalidArgument(
            "no index canister registered for logical graph".into(),
        ));
    }

    let mut seen: std::collections::HashSet<(ShardId, u32)> = std::collections::HashSet::new();
    let mut after: Option<PropertyPostingCursor> = None;
    let mut target_idx = 0usize;

    while target_idx < targets.len() {
        let principal = targets[target_idx];
        let client = RouterIndexClient::new(principal);
        let page = fetch_page(client.clone(), after).await.map_err(|e| {
            RouterError::InvalidArgument(format!("property-index lookup failed: {e}"))
        })?;

        let label_hits = filter_hits(client, u32::from(label_id.raw()), page.hits)
            .await
            .map_err(|e| {
                RouterError::InvalidArgument(format!("property-index label filter failed: {e}"))
            })?;

        for hit in label_hits {
            if !seen.insert((hit.shard_id, hit.vertex_id)) {
                continue;
            }
            if seen.len() > MAX_VECTOR_SEARCH_FILTER_CANDIDATES {
                return Err(RouterError::InvalidArgument(format!(
                    "SEARCH ... WHERE candidate set exceeds maximum of {MAX_VECTOR_SEARCH_FILTER_CANDIDATES}"
                )));
            }
        }

        if page.done {
            target_idx += 1;
            after = None;
        } else {
            after = page.next;
        }
    }

    Ok(seen
        .into_iter()
        .map(|(shard_id, vertex_id)| VectorSubject::Vertex {
            shard_id,
            vertex_id,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facade::stable::{embedding_name_catalog, vector_index_catalog};
    use crate::facade::store::catalog_test_support;
    use candid::Principal;
    use gleaph_graph_kernel::entry::{GraphId, VertexLabelId};
    use gleaph_graph_kernel::federation::ShardId;
    use gleaph_graph_kernel::index::{PostingHit, PostingHitPage, PropertyPostingCursor};
    use gleaph_graph_kernel::search_scoring::EXPAND_HIT_FLOOR;
    use gleaph_graph_kernel::search_weights::RerankWeight;
    use gleaph_graph_kernel::vector_index::MAX_VECTOR_SEARCH_FILTER_CANDIDATES;
    use gleaph_graph_kernel::vector_index::{
        VectorEncoding, VectorIndexKind, VectorMetric, VectorSearchHit, VectorSearchRequest,
        VectorSearchResult, VectorSubject,
    };
    use leaph_gql::Value;
    use leaph_gql::ast::{Expr, ExprKind};
    use leaph_gql_planner::plan::{SearchOutputKind, SearchOutputPlan, SearchProviderPlan};
    use std::collections::BTreeMap;
    use std::sync::Arc;

    /// The vector path end to end: hits converted by the metric, then seeded.
    fn seeds_from_hits(
        binding: &str,
        alias: &str,
        required_label_ids: &[VertexLabelId],
        hits: &[VectorSearchHit],
        metric: VectorMetric,
    ) -> Result<BTreeMap<ShardId, SeedRelationWire>, RouterError> {
        build_search_seeds(
            binding,
            alias,
            required_label_ids,
            &vector_candidates(hits, metric)?,
        )
    }

    /// The vector path end to end: hits converted by the metric, then resolved per shard.
    fn wires_from_hits(
        binding: &str,
        alias: &str,
        hits: &[VectorSearchHit],
        metric: VectorMetric,
        graph_id: GraphId,
        store: &RouterStore,
    ) -> Result<BTreeMap<ShardId, ResolvedSearchWire>, RouterError> {
        build_resolved_search_wires(
            binding,
            alias,
            &vector_candidates(hits, metric)?,
            graph_id,
            store,
        )
    }

    fn vector_search_unreachable() -> impl FnMut(
        Principal,
        VectorSearchRequest,
    ) -> std::future::Ready<
        Result<VectorSearchResult, RouterError>,
    > {
        |_target, _req| {
            std::future::ready(Err(RouterError::Internal(
                "vector_search should not be called in this test".into(),
            )))
        }
    }

    fn vector_search_counter(
        hits: Vec<VectorSearchHit>,
    ) -> (
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
        impl FnMut(
            Principal,
            VectorSearchRequest,
        ) -> std::future::Ready<Result<VectorSearchResult, RouterError>>,
    ) {
        let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count_clone = count.clone();
        let hits = std::sync::Arc::new(hits);
        let mock = move |_target, _req: VectorSearchRequest| {
            count_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            std::future::ready(Ok(VectorSearchResult {
                hits: (*hits).clone(),
            }))
        };
        (count, mock)
    }

    fn bound_anchor_plan() -> PhysicalPlan {
        PhysicalPlan::from_ops(vec![
            PlanOp::CartesianProduct {
                left: vec![
                    PlanOp::NodeScan {
                        variable: "anchor".into(),
                        label: Some("Film".into()),
                        property_projection: Some(Arc::from(vec![
                            Str::from("embedding"),
                            Str::from("qid"),
                        ])),
                    },
                    PlanOp::PropertyFilter {
                        predicates: vec![],
                        stage: 0,
                    },
                ],
                right: vec![
                    PlanOp::NodeScan {
                        variable: "f".into(),
                        label: Some("Film".into()),
                        property_projection: None,
                    },
                    PlanOp::Search {
                        binding: "f".into(),
                        provider: SearchProviderPlan::VectorIndex {
                            text: None,
                            index_name: vec!["film_embedding".into()],
                            query: Expr::new(ExprKind::PropertyAccess {
                                expr: Box::new(Expr::new(ExprKind::Variable("anchor".into()))),
                                property: "embedding".into(),
                            }),
                            limit: Expr::int(8),
                            filter: None,
                            expand: None,
                            rerank: None,
                        },
                        output: SearchOutputPlan {
                            kind: SearchOutputKind::Score,
                            alias: "similarity".into(),
                        },
                    },
                ],
            },
            PlanOp::Project {
                columns: vec![ProjectColumn {
                    expr: Expr::new(ExprKind::Variable("f".into())),
                    alias: None,
                }],
                distinct: false,
            },
        ])
    }

    #[test]
    fn flatten_cartesian_products_lifts_a_bound_anchor_prefix() {
        let flat = flatten_cartesian_products(bound_anchor_plan().ops().to_vec());
        let vars: Vec<&str> = flat
            .iter()
            .filter_map(|op| match op {
                PlanOp::NodeScan { variable, .. } => Some(variable.as_ref()),
                _ => None,
            })
            .collect();
        assert_eq!(vars, vec!["anchor", "f"]);
        assert_eq!(
            flat.iter()
                .filter(|op| matches!(op, PlanOp::Search { .. }))
                .count(),
            1
        );
    }

    #[test]
    fn rewrite_bound_anchor_plan_keeps_the_prefix_and_removes_virtual_embedding() {
        let flat = PhysicalPlan::from_ops(flatten_cartesian_products(
            bound_anchor_plan().ops().to_vec(),
        ));
        let rewritten = rewrite_bound_anchor_plan(&flat, &[9, 8, 7], "anchor").expect("rewrite");
        let anchor_projection = rewritten
            .ops()
            .iter()
            .find_map(|op| match op {
                PlanOp::NodeScan {
                    variable,
                    property_projection,
                    ..
                } if variable.as_ref() == "anchor" => Some(property_projection.clone()),
                _ => None,
            })
            .expect("the anchor prefix stays in the dispatch so the anchor remains a binding");
        let anchor_projection = anchor_projection.expect("stored properties stay projected");
        assert_eq!(
            anchor_projection
                .iter()
                .map(AsRef::as_ref)
                .collect::<Vec<_>>(),
            vec!["qid"],
            "the virtual embedding field is not a Graph property"
        );
        assert_eq!(rewritten.ops().len(), flat.ops().len());
        let search = rewritten
            .ops()
            .iter()
            .find_map(|op| match op {
                PlanOp::Search { provider, .. } => Some(provider.query()),
                _ => None,
            })
            .expect("search");
        assert!(matches!(
            &search.kind,
            ExprKind::Literal(Value::Bytes(bytes)) if bytes.as_slice() == [9u8, 8, 7]
        ));
    }

    #[test]
    fn rewrite_bound_anchor_plan_leaves_anchor_references_after_search_intact() {
        // `MATCH (anchor) MATCH (f) SEARCH f ... FOR anchor.embedding ... WHERE f.title_ja <>
        // anchor.title_ja RETURN anchor.title_ja, f`: the anchor is a real binding after SEARCH,
        // so a filter and a projection over it pass through unchanged.
        let anchor_title = || {
            Expr::new(ExprKind::PropertyAccess {
                expr: Box::new(Expr::new(ExprKind::Variable("anchor".into()))),
                property: "title_ja".into(),
            })
        };
        let mut ops = flatten_cartesian_products(bound_anchor_plan().ops().to_vec());
        let search_idx = ops
            .iter()
            .position(|op| matches!(op, PlanOp::Search { .. }))
            .expect("search");
        let condition = Expr::new(ExprKind::Literal(Value::Bool(true)));
        ops.insert(search_idx + 1, PlanOp::Filter { condition });
        if let Some(PlanOp::Project { columns, .. }) = ops.last_mut() {
            columns.insert(
                0,
                ProjectColumn {
                    expr: anchor_title(),
                    alias: Some(Str::from("anchor_title")),
                },
            );
        }
        let plan = PhysicalPlan::from_ops(ops);
        let rewritten = rewrite_bound_anchor_plan(&plan, &[1], "anchor").expect("rewrite");
        let project = rewritten
            .ops()
            .iter()
            .find_map(|op| match op {
                PlanOp::Project { columns, .. } => Some(columns),
                _ => None,
            })
            .expect("project");
        assert_eq!(project[0].expr, anchor_title());
        assert!(
            rewritten
                .ops()
                .iter()
                .any(|op| matches!(op, PlanOp::Filter { .. }))
        );
    }

    fn non_leading_search_plan_with_distance() -> PhysicalPlan {
        PhysicalPlan::from_ops(vec![
            PlanOp::NodeScan {
                variable: "a".into(),
                label: Some("Author".into()),
                property_projection: None,
            },
            PlanOp::Search {
                binding: "d".into(),
                provider: SearchProviderPlan::VectorIndex {
                    text: None,
                    index_name: vec!["doc_vec".into()],
                    query: bytes_expr(vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]),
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
                columns: vec![],
                distinct: false,
            },
        ])
    }

    fn non_leading_search_plan_with_score() -> PhysicalPlan {
        PhysicalPlan::from_ops(vec![
            PlanOp::NodeScan {
                variable: "a".into(),
                label: Some("Author".into()),
                property_projection: None,
            },
            PlanOp::Search {
                binding: "d".into(),
                provider: SearchProviderPlan::VectorIndex {
                    text: None,
                    index_name: vec!["doc_vec".into()],
                    query: bytes_expr(vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]),
                    limit: Expr::int(10),
                    filter: None,
                    expand: None,
                    rerank: None,
                },
                output: SearchOutputPlan {
                    kind: SearchOutputKind::Score,
                    alias: "similarity".into(),
                },
            },
            PlanOp::Project {
                columns: vec![],
                distinct: false,
            },
        ])
    }

    fn bytes_expr(b: Vec<u8>) -> Expr {
        Expr::new(ExprKind::Literal(Value::Bytes(b)))
    }

    fn param_expr(name: &str) -> Expr {
        Expr::new(ExprKind::Parameter(name.to_owned()))
    }

    fn search_plan_with_distance() -> PhysicalPlan {
        PhysicalPlan::from_ops(vec![
            PlanOp::NodeScan {
                variable: "d".into(),
                label: None,
                property_projection: None,
            },
            PlanOp::Search {
                binding: "d".into(),
                provider: SearchProviderPlan::VectorIndex {
                    text: None,
                    index_name: vec!["doc_vec".into()],
                    query: bytes_expr(vec![1, 2, 3]),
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
                columns: vec![],
                distinct: false,
            },
        ])
    }

    #[test]
    fn search_query_value_strips_dollar_prefix_for_router_params() {
        let params = BTreeMap::from([("query".to_string(), Value::Bytes(vec![4, 5, 6]))]);
        assert_eq!(
            search_query_value(&param_expr("$query"), &params, None).unwrap(),
            SearchQueryValue::Vector(vec![4, 5, 6])
        );
    }

    #[test]
    fn resolve_limit_u32_strips_dollar_prefix_for_router_params() {
        let params = BTreeMap::from([("k".to_string(), Value::Int64(42))]);
        assert_eq!(resolve_limit_u32(&param_expr("$k"), &params).unwrap(), 42);
    }

    // ════════════════════════════════════════════════════════════════════
    // ADR 0078 unit matrix: deepening arithmetic, stop transitions,
    // truncated-marker wiring, and the row cap.
    // ════════════════════════════════════════════════════════════════════

    #[test]
    fn deepening_stop_state_transitions() {
        const K: u32 = 10;
        // Convergence wins over every exhaustion signal and never truncates.
        for exhausted in [false, true] {
            for allowed in [false, true] {
                assert_eq!(
                    deepening_stop(u64::from(K), K, exhausted, allowed),
                    Some(DeepeningStop::Converged),
                    "rows == k must converge (exhausted={exhausted}, allowed={allowed})"
                );
                assert_eq!(
                    deepening_stop(u64::from(K) + 5, K, exhausted, allowed),
                    Some(DeepeningStop::Converged)
                );
            }
        }
        // k-1 authorized rows with the budget spent: partial + truncated (budget reason).
        assert_eq!(
            deepening_stop(u64::from(K - 1), K, false, false),
            Some(DeepeningStop::BudgetExhausted)
        );
        // k-1 authorized rows with candidates gone: partial + truncated (exhaustion).
        assert_eq!(
            deepening_stop(u64::from(K - 1), K, true, true),
            Some(DeepeningStop::CandidatesExhausted)
        );
        // k-1 rows with room left: keep deepening.
        assert_eq!(deepening_stop(u64::from(K - 1), K, false, true), None);
        // Zero rows behave like any other shortage.
        assert_eq!(deepening_stop(0, K, false, true), None);
        assert_eq!(
            deepening_stop(0, K, true, true),
            Some(DeepeningStop::CandidatesExhausted)
        );

        // Wrong-implementation probe: a stub classifier that reports Converged whenever
        // candidates are exhausted would mask genuine truncation; the exact-variant
        // assertions above fail for it. A stub that never stops would fail the `None`
        // assertions by returning early exhaustion instead.
    }

    use gleaph_graph_kernel::plan_exec::SearchChainReceiptRecord;

    fn non_leading_receipt_totals(receipt: &[SearchChainReceiptRecord]) -> ChainReceiptTotals {
        let mut totals = ChainReceiptTotals::default();
        for entry in receipt {
            totals.dispatched += entry.dispatched;
            totals.chain_survivors += entry.chain_survivors;
        }
        totals
    }

    #[test]
    fn non_leading_deepening_stop_matches_leading_signal_but_skips_the_cap() {
        // ADR 0092: the NonLeading classifier runs on the cumulative chain-survivor
        // receipt. Matrix over loss / sparsity / converged × budget states.
        const K: u32 = 2;

        // Convergence wins over every exhaustion signal: cumulative survivors >= k is a
        // complete answer regardless of budget or candidate state.
        for exhausted in [false, true] {
            for allowed in [false, true] {
                for (dispatched, survivors) in [(2u64, 2u64), (7, 5), (9, 2)] {
                    assert_eq!(
                        non_leading_deepening_stop(
                            ChainReceiptTotals {
                                dispatched,
                                chain_survivors: survivors,
                            },
                            K,
                            exhausted,
                            allowed,
                        ),
                        Some(DeepeningStop::Converged),
                        "survivors >= k must converge ({dispatched}, {survivors}, \
                         exhausted={exhausted}, allowed={allowed})"
                    );
                }
            }
        }

        // Authorization loss (survivors < dispatched) with room left: keep deepening (ADR
        // 0082 recovery), even at zero rows.
        assert_eq!(
            non_leading_deepening_stop(
                ChainReceiptTotals {
                    dispatched: 2,
                    chain_survivors: 0,
                },
                K,
                false,
                true,
            ),
            None,
            "chain loss observed with budget left must deepen"
        );
        assert_eq!(
            non_leading_deepening_stop(
                ChainReceiptTotals {
                    dispatched: 3,
                    chain_survivors: 1,
                },
                K,
                false,
                true,
            ),
            None
        );

        // Authorization loss with the budget spent: truncated (budget reason).
        assert_eq!(
            non_leading_deepening_stop(
                ChainReceiptTotals {
                    dispatched: 2,
                    chain_survivors: 0,
                },
                K,
                false,
                false,
            ),
            Some(DeepeningStop::BudgetExhausted)
        );

        // Sparsity: survivors == dispatched < k with budget left — the global top-k was
        // consumed with no chain loss, so the join was sparse; complete, non-truncated.
        assert_eq!(
            non_leading_deepening_stop(
                ChainReceiptTotals {
                    dispatched: 3,
                    chain_survivors: 3,
                },
                4,
                false,
                true,
            ),
            Some(DeepeningStop::Sparsity)
        );
        assert_eq!(
            non_leading_deepening_stop(
                ChainReceiptTotals {
                    dispatched: 1,
                    chain_survivors: 1,
                },
                K,
                false,
                true,
            ),
            Some(DeepeningStop::Sparsity),
            "zero-joined survivor with no chain loss is sparsity, not deepening (ADR 0034 \
             Slice 5 empty answer)"
        );

        // Candidate exhaustion dominates loss/sparsity below k: the fully-consumed universe
        // is a complete answer for NonLeading receipts (ADR 0092 exhaustion rule).
        assert_eq!(
            non_leading_deepening_stop(
                ChainReceiptTotals {
                    dispatched: 2,
                    chain_survivors: 0,
                },
                K,
                true,
                true,
            ),
            Some(DeepeningStop::CandidatesExhausted)
        );
        assert_eq!(
            non_leading_deepening_stop(
                ChainReceiptTotals {
                    dispatched: 2,
                    chain_survivors: 1,
                },
                K,
                true,
                true,
            ),
            Some(DeepeningStop::CandidatesExhausted),
            "no-loss short universe (sparsity below k) exhausted is still a complete answer"
        );
        // Budget exhaustion truncates even when the universe is exhausted (checked first).
        assert_eq!(
            non_leading_deepening_stop(
                ChainReceiptTotals {
                    dispatched: 2,
                    chain_survivors: 0,
                },
                K,
                true,
                false,
            ),
            Some(DeepeningStop::BudgetExhausted)
        );
    }

    #[test]
    fn search_chain_receipt_totals_aggregates_shards() {
        // Multi-shard receipts aggregate to per-shard sums (dispatched and survivors
        // independently).
        let receipt = vec![
            SearchChainReceiptRecord {
                shard_id: 7,
                dispatched: 3,
                chain_survivors: 2,
            },
            SearchChainReceiptRecord {
                shard_id: 9,
                dispatched: 4,
                chain_survivors: 0,
            },
            SearchChainReceiptRecord {
                shard_id: 11,
                dispatched: 1,
                chain_survivors: 1,
            },
        ];
        assert_eq!(
            non_leading_receipt_totals(&receipt),
            ChainReceiptTotals {
                dispatched: 8,
                chain_survivors: 3,
            }
        );
        // The empty receipt (no dispatched candidates anywhere) sums to zero.
        assert_eq!(
            non_leading_receipt_totals(&[]),
            ChainReceiptTotals::default()
        );
        // Zero-hit shards are reported explicitly and count as dispatched.
        let zero_hit = vec![SearchChainReceiptRecord {
            shard_id: 7,
            dispatched: 0,
            chain_survivors: 0,
        }];
        assert_eq!(
            non_leading_receipt_totals(&zero_hit),
            ChainReceiptTotals::default()
        );
    }

    #[test]
    fn search_chain_receipt_totals_fails_closed_on_missing_receipt() {
        // A SEARCH-bearing execution without a receipt is a cross-stream bug: fail closed,
        // never degrade the convergence signal (ADR 0092).
        let bare = GqlQueryResult::row_count_only(1);
        assert!(search_chain_receipt_totals(&bare).is_err());
        // Present receipts always succeed.
        let with_receipt = GqlQueryResult {
            row_count: 1,
            rows_blob: None,
            phase: None,
            token: None,
            truncated: None,
            search_chain_receipt: Some(vec![SearchChainReceiptRecord {
                shard_id: 0,
                dispatched: 1,
                chain_survivors: 1,
            }]),
            next_page: None,
            decimal_scales: None,
        };
        assert_eq!(
            search_chain_receipt_totals(&with_receipt).expect("receipt"),
            ChainReceiptTotals {
                dispatched: 1,
                chain_survivors: 1,
            }
        );
    }

    fn encoded_rows(n: usize) -> Vec<u8> {
        use gleaph_gql_ic_wire::{GqlWireRow, GqlWireRows, GqlWireValue};
        let rows = GqlWireRows {
            rows: (0..n)
                .map(|i| GqlWireRow {
                    columns: vec![("d".to_owned(), GqlWireValue::Uint64(i as u64))],
                })
                .collect(),
        };
        encode_rows_blob(&rows).expect("encode rows")
    }

    #[test]
    fn cap_result_rows_keeps_deterministic_prefix_and_count() {
        // Oversampled survivors exceed the requested k: rows are capped to the k-prefix
        // and row_count follows the materialized rows.
        let mut result = GqlQueryResult {
            row_count: 6,
            rows_blob: Some(encoded_rows(6)),
            phase: None,
            token: None,
            truncated: None,
            search_chain_receipt: None,
            next_page: None,
            decimal_scales: None,
        };
        cap_result_rows(&mut result, 4).expect("cap");
        assert_eq!(result.row_count, 4);
        let decoded = decode_rows_blob(result.rows_blob.as_deref().expect("blob")).expect("decode");
        assert_eq!(decoded.rows.len(), 4);
        assert!(matches!(
            &decoded.rows[0].columns[0].1,
            GqlWireValue::Uint64(0)
        ));

        // At or below the cap the result passes through byte-identically.
        let exact = GqlQueryResult {
            row_count: 4,
            rows_blob: Some(encoded_rows(4)),
            phase: None,
            token: None,
            truncated: None,
            search_chain_receipt: None,
            next_page: None,
            decimal_scales: None,
        };
        let mut passthrough = exact.clone();
        cap_result_rows(&mut passthrough, 4).expect("cap");
        assert_eq!(passthrough, exact);

        // Count-only results carry nothing to cap.
        let mut count_only = GqlQueryResult {
            row_count: 9,
            rows_blob: None,
            phase: None,
            token: None,
            truncated: None,
            search_chain_receipt: None,
            next_page: None,
            decimal_scales: None,
        };
        cap_result_rows(&mut count_only, 4).expect("cap");
        assert_eq!(count_only.row_count, 9);
    }

    fn vertex(vertex_id: u32) -> VectorSubject {
        VectorSubject::Vertex {
            shard_id: ShardId::new(0),
            vertex_id,
        }
    }

    fn vector_hit(vertex_id: u32, distance: f32) -> VectorSearchHit {
        VectorSearchHit {
            subject: vertex(vertex_id),
            distance,
            passage: 0,
        }
    }

    fn text_hit(vertex_id: u32, score: u32) -> TextCandidate {
        TextCandidate {
            subject: vertex(vertex_id),
            score,
        }
    }

    const EQUAL: HybridWeights = HybridWeights {
        vector: FusionWeight::ONE,
        text: FusionWeight::ONE,
    };

    #[test]
    fn hybrid_candidates_rank_by_rrf_and_bind_the_fused_score() {
        // Vector: 1, 3, 4. Text: 2, 3. Vertex 3 is second in both.
        let vector = [vector_hit(1, 0.0), vector_hit(3, 1.0), vector_hit(4, 2.0)];
        let text = [text_hit(2, 9), text_hit(3, 1)];
        let fused = hybrid_candidates(&vector, &text, SearchFusion::Rank, EQUAL);
        let order: Vec<VectorSubject> = fused.iter().map(|c| c.subject).collect();
        assert_eq!(
            order,
            vec![vertex(3), vertex(1), vertex(2), vertex(4)],
            "agreement first, then the mirrored top hits by key"
        );
        assert_eq!(fused[0].value, 2.0 / 62.0);
        assert_eq!(fused[3].value, 1.0 / 63.0);
    }

    #[test]
    fn hybrid_candidates_scale_each_ranking_by_its_weight() {
        // Vector: 1, 2. Text: 2, 1. Equal weights tie; a heavier TEXT puts 2 first.
        let vector = [vector_hit(1, 0.0), vector_hit(2, 1.0)];
        let text = [text_hit(2, 5), text_hit(1, 4)];
        let weights = HybridWeights {
            vector: FusionWeight::new(0.5).expect("weight"),
            text: FusionWeight::new(2.0).expect("weight"),
        };
        let fused = hybrid_candidates(&vector, &text, SearchFusion::Rank, weights);
        assert_eq!(fused[0].subject, vertex(2));
        assert_eq!(fused[0].value, 0.5 / 62.0 + 2.0 / 61.0);
    }

    #[test]
    fn hybrid_candidates_by_score_weigh_normalized_scores_seventy_thirty() {
        // Vector distances 0.1 / 0.2 / 0.5 -> similarity 1, 0.75, 0. TEXT 40 / 10 -> 1, 0.
        let vector = [vector_hit(1, 0.1), vector_hit(2, 0.2), vector_hit(3, 0.5)];
        let text = [text_hit(3, 40), text_hit(2, 10)];
        let weights = HybridWeights::defaults(SearchFusion::Score, TextShare::default());
        let fused = hybrid_candidates(&vector, &text, SearchFusion::Score, weights);
        let order: Vec<VectorSubject> = fused.iter().map(|c| c.subject).collect();
        assert_eq!(order, vec![vertex(1), vertex(2), vertex(3)]);
        assert!((fused[0].value - 0.7).abs() < 1e-9);
        assert!((fused[1].value - 0.7 * 0.75).abs() < 1e-6);
        assert!((fused[2].value - 0.3).abs() < 1e-9);
        // Rank fusion over the same lists ignores the margins: 3, last by vector distance but
        // first by TEXT, beats the vector's clear top hit.
        let ranked = hybrid_candidates(&vector, &text, SearchFusion::Rank, EQUAL);
        assert_eq!(ranked[0].subject, vertex(3));
    }

    #[test]
    fn score_fusion_is_the_default_and_its_weights_default_to_seventy_thirty() {
        assert_eq!(DEFAULT_SEARCH_FUSION, SearchFusion::Score);
        let score = HybridWeights::defaults(SearchFusion::Score, TextShare::default());
        assert_eq!(score.vector, FusionWeight::new(0.7).expect("weight"));
        assert_eq!(score.text, FusionWeight::new(0.3).expect("weight"));
        let rank = HybridWeights::defaults(SearchFusion::Rank, TextShare::default());
        assert_eq!(rank, EQUAL);
        // An index's TEXT share replaces the score fusion's split, not rank fusion's.
        let tuned = TextShare::new(0.2).expect("share");
        let score = HybridWeights::defaults(SearchFusion::Score, tuned);
        assert_eq!(score.vector, FusionWeight::new(1.0 - 0.2).expect("weight"));
        assert_eq!(score.text, FusionWeight::new(0.2).expect("weight"));
        assert_eq!(HybridWeights::defaults(SearchFusion::Rank, tuned), EQUAL);
    }

    #[test]
    fn fusion_weights_take_numbers_and_refuse_the_rest() {
        let literal = |value: Value| Expr::new(ExprKind::Literal(value));
        let params = BTreeMap::from([("w".to_string(), Value::Int64(3))]);
        assert_eq!(
            resolve_fusion_weight(None, &params, FusionWeight::ONE).expect("default"),
            FusionWeight::ONE
        );
        assert_eq!(
            resolve_fusion_weight(
                Some(&literal(Value::Float64(0.3))),
                &params,
                FusionWeight::ONE
            )
            .expect("float"),
            FusionWeight::new(0.3).expect("weight")
        );
        assert_eq!(
            resolve_fusion_weight(
                Some(&Expr::new(ExprKind::Parameter("w".into()))),
                &params,
                FusionWeight::ONE
            )
            .expect("parameter"),
            FusionWeight::new(3.0).expect("weight")
        );
        for bad in [
            Value::Float64(0.0),
            Value::Int32(-1),
            Value::Text("1".into()),
        ] {
            assert!(
                matches!(
                    resolve_fusion_weight(Some(&literal(bad.clone())), &params, FusionWeight::ONE),
                    Err(RouterError::InvalidArgument(_))
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn hybrid_text_round_asks_top_n_and_reports_exhaustion() {
        let text = HybridText {
            shard_id: ShardId::new(0),
            source: HybridTextSource::Top {
                target: Principal::anonymous(),
                query: "wombat".into(),
            },
            fusion: SearchFusion::Rank,
            weights: EQUAL,
        };
        let mut asked = Vec::new();
        let mut ranking = |request: TextRankingRequest| {
            asked.push(request.ranking.clone());
            std::future::ready(Ok(vec![
                TextHitWire { key: 9, score: 5 },
                TextHitWire { key: 4, score: 7 },
            ]))
        };
        let (subjects, exhausted) =
            pollster::block_on(hybrid_text_round(&text, 2, &mut ranking)).expect("round");
        assert_eq!(
            subjects,
            vec![text_hit(4, 7), text_hit(9, 5)],
            "best score first, scores kept"
        );
        assert!(!exhausted, "a full window may have more behind it");
        let (_, exhausted) =
            pollster::block_on(hybrid_text_round(&text, 4, &mut ranking)).expect("round");
        assert!(exhausted, "two hits for a window of four is all TEXT has");
        assert_eq!(asked, vec![TextRanking::Top(2), TextRanking::Top(4)]);
    }

    #[test]
    fn hybrid_text_round_slices_candidates_scored_once() {
        let text = HybridText {
            shard_id: ShardId::new(0),
            source: HybridTextSource::Among(
                [(8, 9), (2, 6), (5, 1)]
                    .into_iter()
                    .map(|(vertex, score)| RankedText { vertex, score })
                    .collect(),
            ),
            fusion: SearchFusion::Rank,
            weights: EQUAL,
        };
        let mut ranking =
            |_: TextRankingRequest| -> std::future::Ready<Result<Vec<TextHitWire>, RouterError>> {
                panic!("candidates were scored before the rounds")
            };
        let (subjects, exhausted) =
            pollster::block_on(hybrid_text_round(&text, 2, &mut ranking)).expect("round");
        assert_eq!(subjects, vec![text_hit(8, 9), text_hit(2, 6)]);
        assert!(!exhausted);
        let (subjects, exhausted) =
            pollster::block_on(hybrid_text_round(&text, 4, &mut ranking)).expect("round");
        assert_eq!(subjects.len(), 3);
        assert!(exhausted);
    }

    #[test]
    fn hybrid_windows_start_at_the_minimum_and_share_one_cap() {
        let hybrid = Retrieval::Hybrid(HybridText {
            shard_id: ShardId::new(0),
            source: HybridTextSource::Among(Vec::new()),
            fusion: SearchFusion::Rank,
            weights: EQUAL,
        });
        assert_eq!(
            hybrid.window(10),
            (HYBRID_MIN_RANK_WINDOW, HYBRID_MAX_RANK_WINDOW)
        );
        assert_eq!(hybrid.window(500), (500, HYBRID_MAX_RANK_WINDOW));
        assert_eq!(Retrieval::Vector.window(10).0, 10);
        const {
            assert!(HYBRID_MAX_RANK_WINDOW <= MAX_SEARCH_K);
            assert!(HYBRID_MAX_RANK_WINDOW as usize <= MAX_VECTOR_SEARCH_FILTER_CANDIDATES);
        }
    }

    #[test]
    fn truncated_marker_rides_only_search_results() {
        // Non-search results keep the additive field at None; search results attach an
        // explicit Some(_) marker (wrong-implementation probe: a builder that leaves
        // `truncated` unset fails these asserts).
        let plain = GqlQueryResult::row_count_only(3);
        assert_eq!(plain.truncated, None);

        let converged = GqlQueryResult::row_count_only(10).with_truncated(false);
        assert_eq!(converged.truncated, Some(false));

        let truncated = GqlQueryResult {
            row_count: 2,
            rows_blob: None,
            phase: None,
            token: None,
            truncated: None,
            search_chain_receipt: None,
            next_page: None,
            decimal_scales: None,
        }
        .with_truncated(true);
        assert_eq!(truncated.truncated, Some(true));
    }

    #[test]
    fn try_execute_gql_search_rejects_non_query_mode() {
        let store = RouterStore::new();
        store.init_from_args(&crate::init::RouterInitArgs {
            issuing_principal: Principal::anonymous(),
            initial_admins: vec![],
            provision_canister: None,
        });
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::NodeScan {
                variable: "d".into(),
                label: None,
                property_projection: None,
            },
            PlanOp::Search {
                binding: "d".into(),
                provider: SearchProviderPlan::VectorIndex {
                    text: None,
                    index_name: vec!["doc_vec".into()],
                    query: bytes_expr(vec![1, 2, 3]),
                    limit: Expr::int(1),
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
                columns: vec![],
                distinct: false,
            },
        ]);
        let result = pollster::block_on(try_execute_gql_search(
            SearchEntry {
                plan: &plan,
                graph_id: GraphId::from_raw(0),
                params_blob: &[],
                mode: GqlExecutionMode::Update,
                stats: &RouterGraphStats::from_catalog(
                    GraphId::from_raw(0),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                ),
                store: &store,
                caller: Principal::anonymous(),
            },
            vector_search_unreachable(),
        ));
        let err = result.unwrap_err();
        assert!(
            err.to_string().contains("only supports query mode"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn try_execute_gql_search_rejects_dml_tail() {
        let store = RouterStore::new();
        store.init_from_args(&crate::init::RouterInitArgs {
            issuing_principal: Principal::anonymous(),
            initial_admins: vec![],
            provision_canister: None,
        });
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::NodeScan {
                variable: "d".into(),
                label: None,
                property_projection: None,
            },
            PlanOp::Search {
                binding: "d".into(),
                provider: SearchProviderPlan::VectorIndex {
                    text: None,
                    index_name: vec!["doc_vec".into()],
                    query: bytes_expr(vec![1, 2, 3]),
                    limit: Expr::int(1),
                    filter: None,
                    expand: None,
                    rerank: None,
                },
                output: SearchOutputPlan {
                    kind: SearchOutputKind::Distance,
                    alias: "distance".into(),
                },
            },
            PlanOp::InsertVertex {
                variable: Some("n".into()),
                labels: vec!["Doc".into()],
                properties: vec![],
            },
        ]);
        let result = pollster::block_on(try_execute_gql_search(
            SearchEntry {
                plan: &plan,
                graph_id: GraphId::from_raw(0),
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &RouterGraphStats::from_catalog(
                    GraphId::from_raw(0),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                ),
                store: &store,
                caller: Principal::anonymous(),
            },
            vector_search_unreachable(),
        ));
        let err = result.unwrap_err();
        assert!(
            err.to_string()
                .contains("cannot be followed by mutation operators"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn search_query_value_accepts_literal_and_parameter() {
        let params = BTreeMap::from([("q".to_string(), Value::Bytes(vec![4, 5, 6]))]);
        assert_eq!(
            search_query_value(&bytes_expr(vec![1, 2, 3]), &params, None).unwrap(),
            SearchQueryValue::Vector(vec![1, 2, 3])
        );
        assert_eq!(
            search_query_value(&param_expr("q"), &params, None).unwrap(),
            SearchQueryValue::Vector(vec![4, 5, 6])
        );
    }

    #[test]
    fn search_query_value_rejects_other_values() {
        let params = BTreeMap::from([("q".to_string(), Value::Int64(42))]);
        let err = search_query_value(&param_expr("q"), &params, None).unwrap_err();
        assert!(
            err.to_string()
                .contains("must evaluate to bytes or a string")
        );
    }

    fn resolve_text(
        text: &str,
        rerank: Option<&RerankQuery>,
        seen: &mut Vec<QueryVectorSource>,
    ) -> QueryVector {
        let params = BTreeMap::from([("q".to_string(), Value::Text(text.into()))]);
        let store = RouterStore::new();
        let expr = param_expr("q");
        futures::executor::block_on(resolve_search_query(
            SearchQueryContext {
                expr: &expr,
                params: &params,
                graph_id: GraphId::from_raw(981_700),
                store: &store,
                index_id: 1,
                target: Principal::from_slice(&[9]),
                model: Some(EmbeddingModelId::BekkoEmbeddingV1A8m),
                model_image: Some([3; 32]),
                rerank,
            },
            None,
            &mut |source: QueryVectorSource| {
                let tokens = match &source {
                    QueryVectorSource::Text {
                        tokens: QueryTokens::Keep,
                        ..
                    } => Some(vec![0.5; 4]),
                    _ => None,
                };
                seen.push(source);
                std::future::ready(Ok(Some(QueryVector {
                    bytes: vec![7u8; 8],
                    tokens,
                })))
            },
        ))
        .unwrap()
    }

    #[test]
    fn resolve_search_query_embeds_text_with_the_index_model() {
        let mut seen = Vec::new();
        let query = resolve_text("猫", None, &mut seen);
        assert_eq!(
            query,
            QueryVector {
                bytes: vec![7u8; 8],
                tokens: None,
            }
        );
        assert_eq!(
            seen,
            [QueryVectorSource::Text {
                model: EmbeddingModelId::BekkoEmbeddingV1A8m,
                image: Some([3; 32]),
                text: "猫".into(),
                tokens: QueryTokens::Skip,
            }]
        );
    }

    #[test]
    fn a_rerank_text_equal_to_the_search_text_is_embedded_once() {
        let mut seen = Vec::new();
        let same = RerankQuery::Text("神戸の港".into());
        let query = resolve_text("神戸の港", Some(&same), &mut seen);
        assert_eq!(query.tokens, Some(vec![0.5; 4]));
        assert!(matches!(
            seen.as_slice(),
            [QueryVectorSource::Text {
                tokens: QueryTokens::Keep,
                ..
            }]
        ));

        let mut seen = Vec::new();
        let other = RerankQuery::Text("港の歴史".into());
        let query = resolve_text("神戸の港", Some(&other), &mut seen);
        assert_eq!(query.tokens, None);
        assert!(matches!(
            seen.as_slice(),
            [QueryVectorSource::Text {
                tokens: QueryTokens::Skip,
                ..
            }]
        ));
    }

    #[test]
    fn search_query_text_needs_an_index_model() {
        let params = BTreeMap::from([("q".to_string(), Value::Text("猫の写真".into()))]);
        let model = EmbeddingModelId::BekkoEmbeddingV1A8m;
        assert_eq!(
            search_query_value(&param_expr("q"), &params, Some(model)).unwrap(),
            SearchQueryValue::Text {
                model,
                text: "猫の写真".into(),
            }
        );
        let err = search_query_value(&param_expr("q"), &params, None).unwrap_err();
        assert!(err.to_string().contains("OPTIONS { model"));
    }

    #[test]
    fn resolve_limit_u32_accepts_literal_and_parameter() {
        let params = BTreeMap::from([("k".to_string(), Value::Int64(25))]);
        assert_eq!(resolve_limit_u32(&Expr::int(10), &params).unwrap(), 10);
        assert_eq!(resolve_limit_u32(&param_expr("k"), &params).unwrap(), 25);
    }

    #[test]
    fn resolve_limit_u32_rejects_non_positive_and_overflow() {
        let params = BTreeMap::new();
        assert!(resolve_limit_u32(&Expr::int(0), &params).is_err());
        assert!(resolve_limit_u32(&Expr::int(-1), &params).is_err());
        assert!(resolve_limit_u32(&bytes_expr(vec![]), &params).is_err());
    }

    #[test]
    fn build_search_seeds_groups_hits_by_shard_and_carries_distance_alias() {
        let hits = vec![
            VectorSearchHit {
                subject: VectorSubject::Vertex {
                    shard_id: ShardId::new(0),
                    vertex_id: 7,
                },
                distance: 1.25f32,
                passage: 0,
            },
            VectorSearchHit {
                subject: VectorSubject::Vertex {
                    shard_id: ShardId::new(1),
                    vertex_id: 9,
                },
                distance: 2.5f32,
                passage: 0,
            },
        ];
        let by_shard = seeds_from_hits("d", "distance", &[], &hits, VectorMetric::L2Squared)
            .expect("build seeds");
        assert_eq!(by_shard.len(), 2);

        let shard0 = by_shard.get(&ShardId::new(0)).unwrap();
        assert_eq!(shard0.rows.len(), 1);
        assert_eq!(shard0.rows[0].vertex_bindings[0].local_vertex_id, 7);
        assert_eq!(shard0.rows[0].float64_bindings[0].value, 1.25f64);

        let shard1 = by_shard.get(&ShardId::new(1)).unwrap();
        assert_eq!(shard1.rows[0].vertex_bindings[0].local_vertex_id, 9);
        assert_eq!(shard1.rows[0].float64_bindings[0].value, 2.5f64);
    }

    #[test]
    fn build_search_seeds_includes_required_label_ids() {
        let hits = vec![VectorSearchHit {
            subject: VectorSubject::Vertex {
                shard_id: ShardId::new(0),
                vertex_id: 5,
            },
            distance: 0.0f32,
            passage: 0,
        }];
        let by_shard = seeds_from_hits(
            "d",
            "distance",
            &[VertexLabelId::from_raw(3)],
            &hits,
            VectorMetric::L2Squared,
        )
        .expect("build seeds");
        assert_eq!(
            by_shard[&ShardId::new(0)].rows[0].vertex_bindings[0].required_vertex_label_ids,
            vec![3]
        );
    }

    #[test]
    fn build_search_seeds_rejects_duplicate_subject() {
        let hits = vec![
            VectorSearchHit {
                subject: VectorSubject::Vertex {
                    shard_id: ShardId::new(0),
                    vertex_id: 7,
                },
                distance: 1.0f32,
                passage: 0,
            },
            VectorSearchHit {
                subject: VectorSubject::Vertex {
                    shard_id: ShardId::new(0),
                    vertex_id: 7,
                },
                distance: 2.0f32,
                passage: 0,
            },
        ];
        let err = seeds_from_hits("d", "distance", &[], &hits, VectorMetric::L2Squared)
            .expect_err("duplicate hit");
        assert!(
            err.to_string().contains("duplicate vector search hit"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn strip_search_prefix_removes_node_scan_and_search() {
        let plan = search_plan_with_distance();
        let shape = SearchShape {
            binding: "d".into(),
            index_name: vec!["doc_vec".into()],
            query_expr: bytes_expr(vec![]),
            text: None,
            limit_expr: Expr::int(1),
            output_alias: "distance".into(),
            output_kind: SearchOutputKind::Distance,
            required_label_ids: vec![],
            filter_label_id: None,
            filter: None,
            expand: None,
            rerank: None,
        };
        let stripped = strip_search_prefix(&plan, &shape).unwrap();
        assert_eq!(stripped.ops().len(), 1);
        assert!(matches!(stripped.ops()[0], PlanOp::Project { .. }));
    }

    #[test]
    fn strip_search_prefix_rejects_empty_tail() {
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::NodeScan {
                variable: "d".into(),
                label: None,
                property_projection: None,
            },
            PlanOp::Search {
                binding: "d".into(),
                provider: SearchProviderPlan::VectorIndex {
                    text: None,
                    index_name: vec!["doc_vec".into()],
                    query: bytes_expr(vec![]),
                    limit: Expr::int(1),
                    filter: None,
                    expand: None,
                    rerank: None,
                },
                output: SearchOutputPlan {
                    kind: SearchOutputKind::Distance,
                    alias: "distance".into(),
                },
            },
        ]);
        let shape = SearchShape {
            binding: "d".into(),
            index_name: vec!["doc_vec".into()],
            query_expr: bytes_expr(vec![]),
            text: None,
            limit_expr: Expr::int(1),
            output_alias: "distance".into(),
            output_kind: SearchOutputKind::Distance,
            required_label_ids: vec![],
            filter_label_id: None,
            filter: None,
            expand: None,
            rerank: None,
        };
        let err = strip_search_prefix(&plan, &shape).unwrap_err();
        assert!(err.to_string().contains("no tail"));
    }

    #[test]
    fn op_contains_search_detects_nested_search() {
        let inner_search = PhysicalPlan::from_ops(vec![PlanOp::Search {
            binding: "d".into(),
            provider: SearchProviderPlan::VectorIndex {
                text: None,
                index_name: vec!["doc_vec".into()],
                query: bytes_expr(vec![]),
                limit: Expr::int(1),
                filter: None,
                expand: None,
                rerank: None,
            },
            output: SearchOutputPlan {
                kind: SearchOutputKind::Distance,
                alias: "distance".into(),
            },
        }]);
        assert!(op_contains_search(&PlanOp::OptionalMatch {
            sub_plan: inner_search.ops().to_vec(),
        }));
        assert!(op_contains_search(&PlanOp::UseGraph {
            graph_name: vec!["g".into()],
            sub_plan: Some(inner_search.ops().to_vec()),
        }));
        assert!(!op_contains_search(&PlanOp::NodeScan {
            variable: "n".into(),
            label: None,
            property_projection: None,
        }));
    }

    // --- ADR 0034: metric-aware SEARCH shape and seed conversion tests ---

    fn search_plan_with_output(kind: SearchOutputKind, alias: &str) -> PhysicalPlan {
        PhysicalPlan::from_ops(vec![
            PlanOp::NodeScan {
                variable: "d".into(),
                label: None,
                property_projection: None,
            },
            PlanOp::Search {
                binding: "d".into(),
                provider: SearchProviderPlan::VectorIndex {
                    text: None,
                    index_name: vec!["doc_vec".into()],
                    query: bytes_expr(vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]),
                    limit: Expr::int(10),
                    filter: None,
                    expand: None,
                    rerank: None,
                },
                output: SearchOutputPlan {
                    kind,
                    alias: alias.into(),
                },
            },
            PlanOp::Project {
                columns: vec![],
                distinct: false,
            },
        ])
    }

    fn register_vector_index_for_test(
        store: &RouterStore,
        graph_id: GraphId,
        metric: VectorMetric,
    ) {
        register_vector_index_for_test_with_encoding(store, graph_id, metric, VectorEncoding::F32);
    }

    fn register_vector_index_for_test_with_encoding(
        _store: &RouterStore,
        graph_id: GraphId,
        metric: VectorMetric,
        encoding: VectorEncoding,
    ) {
        let name_id = embedding_name_catalog::intern_embedding_name(graph_id, "doc_vec").unwrap();
        let index_name_id = index_name_catalog::intern_index_name(graph_id, "doc_vec").unwrap();
        vector_index_catalog::register_vector_index(
            graph_id,
            crate::facade::stable::vector_index_catalog::VectorIndexDefinition {
                index_id: 1,
                index_name_id,
                embedding_name_id: name_id,
                labels: vec![gleaph_graph_kernel::entry::VertexLabelId::from_raw(1)],
                kind: VectorIndexKind::IvfFlat,
                metric,
                encoding,
                dims: 3,
                model: None,
                target: None,
                search_weights: gleaph_graph_kernel::search_weights::SearchWeights::default(),
                late: None,
                source: None,
            },
            false,
        )
        .unwrap();
        vector_index_catalog::set_vector_index_target(
            graph_id,
            1,
            vector_index_catalog::VectorIndexTarget {
                canister: Principal::from_slice(&[9]),
            },
        )
        .unwrap();
        // Test-only: bypass the dynamic dispatch gate so unit tests can focus on search shape
        // validation and seed wiring without requiring a fully vector-attached shard fleet.
        vector_index_catalog::set_vector_index_activation_state_for_test(
            graph_id,
            1,
            vector_index_catalog::VectorIndexActivationState::Registered,
        )
        .unwrap();
    }

    #[test]
    fn resolve_vector_index_uses_logical_name_not_embedding_field_name() {
        let graph_id = GraphId::from_raw(981_500);
        let embedding_name_id =
            embedding_name_catalog::intern_embedding_name(graph_id, "embedding_field").unwrap();
        let index_name_id =
            index_name_catalog::intern_index_name(graph_id, "logical_vector_idx").unwrap();
        vector_index_catalog::register_vector_index(
            graph_id,
            crate::facade::stable::vector_index_catalog::VectorIndexDefinition {
                index_id: 91,
                index_name_id,
                embedding_name_id,
                labels: vec![gleaph_graph_kernel::entry::VertexLabelId::from_raw(1)],
                kind: VectorIndexKind::IvfFlat,
                metric: VectorMetric::Cosine,
                encoding: VectorEncoding::F32,
                dims: 3,
                model: None,
                target: None,
                search_weights: gleaph_graph_kernel::search_weights::SearchWeights::default(),
                late: None,
                source: None,
            },
            false,
        )
        .unwrap();

        let logical_name = vec!["logical_vector_idx".into()];
        let (index_id, def) = resolve_vector_index(graph_id, &logical_name).expect("logical name");
        assert_eq!(index_id, 91);
        assert_eq!(def.index_name_id, index_name_id);

        let embedding_name = vec!["embedding_field".into()];
        assert!(matches!(
            resolve_vector_index(graph_id, &embedding_name),
            Err(RouterError::NotFound(_))
        ));
    }

    #[test]
    fn try_execute_gql_search_i8_forwards_canonical_f32_query() {
        let (store, _admin, graph_id) = catalog_test_support::setup();
        register_vector_index_for_test_with_encoding(
            &store,
            graph_id,
            VectorMetric::L2Squared,
            VectorEncoding::I8,
        );
        let observed = std::sync::Arc::new(std::sync::Mutex::new(None::<VectorSearchRequest>));
        let observed_by_search = observed.clone();

        let err = pollster::block_on(try_execute_gql_search(
            SearchEntry {
                plan: &search_plan_with_output(SearchOutputKind::Distance, "distance"),
                graph_id,
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &RouterGraphStats::from_catalog(
                    graph_id,
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                ),
                store: &store,
                caller: Principal::anonymous(),
            },
            move |_target, request| {
                *observed_by_search.lock().expect("record vector request") = Some(request);
                std::future::ready(Err(RouterError::Internal(
                    "I8 canonical F32 query reached vector search".into(),
                )))
            },
        ))
        .expect_err("canonical query reaches vector search");
        assert_eq!(
            err,
            RouterError::Internal("I8 canonical F32 query reached vector search".into())
        );
        let request = observed
            .lock()
            .expect("read vector request")
            .take()
            .expect("canonical query was forwarded");
        assert_eq!(request.encoding, VectorEncoding::I8);
        assert_eq!(request.dims, 3);
        assert_eq!(request.query.len(), 3 * 4);
    }

    #[test]
    fn try_execute_gql_search_i8_rejects_stored_stride_query_width() {
        let (store, _admin, graph_id) = catalog_test_support::setup();
        register_vector_index_for_test_with_encoding(
            &store,
            graph_id,
            VectorMetric::L2Squared,
            VectorEncoding::I8,
        );

        let err = pollster::block_on(try_execute_gql_search(
            SearchEntry {
                plan: &search_plan_with_distance(),
                graph_id,
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &RouterGraphStats::from_catalog(
                    graph_id,
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                ),
                store: &store,
                caller: Principal::anonymous(),
            },
            vector_search_unreachable(),
        ))
        .expect_err("I8-width query must be rejected before vector search");
        assert_eq!(
            err,
            RouterError::InvalidArgument(
                "SEARCH query byte length 3 does not match dims*4 12".into()
            )
        );
    }

    #[test]
    fn try_execute_gql_search_rejects_score_on_l2_index() {
        let (store, _admin, graph_id) = catalog_test_support::setup();
        register_vector_index_for_test(&store, graph_id, VectorMetric::L2Squared);
        let plan = search_plan_with_output(SearchOutputKind::Score, "score");
        let result = pollster::block_on(try_execute_gql_search(
            SearchEntry {
                plan: &plan,
                graph_id,
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &RouterGraphStats::from_catalog(
                    graph_id,
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                ),
                store: &store,
                caller: Principal::anonymous(),
            },
            vector_search_unreachable(),
        ));
        let err = result.expect_err("SCORE AS on L2Squared must fail");
        assert!(
            err.to_string().contains("not supported for metric"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn try_execute_gql_search_rejects_distance_on_cosine_index() {
        let (store, _admin, graph_id) = catalog_test_support::setup();
        register_vector_index_for_test(&store, graph_id, VectorMetric::Cosine);
        let plan = search_plan_with_output(SearchOutputKind::Distance, "distance");
        let result = pollster::block_on(try_execute_gql_search(
            SearchEntry {
                plan: &plan,
                graph_id,
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &RouterGraphStats::from_catalog(
                    graph_id,
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                ),
                store: &store,
                caller: Principal::anonymous(),
            },
            vector_search_unreachable(),
        ));
        let err = result.expect_err("DISTANCE AS on Cosine must fail");
        assert!(
            err.to_string().contains("not supported for metric"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn try_execute_gql_search_leading_empty_hits_reaches_graph_dispatch() {
        let (store, _admin, graph_id) = catalog_test_support::setup_with_shard(ShardId::new(0));
        register_vector_index_for_test(&store, graph_id, VectorMetric::L2Squared);
        let (count, mock) = vector_search_counter(vec![]);
        let plan = search_plan_with_output(SearchOutputKind::Distance, "distance");
        let result = pollster::block_on(try_execute_gql_search(
            SearchEntry {
                plan: &plan,
                graph_id,
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &RouterGraphStats::from_catalog(
                    graph_id,
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                ),
                store: &store,
                caller: Principal::anonymous(),
            },
            mock,
        ));
        assert_eq!(
            count.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "vector_search must be invoked exactly once"
        );
        // With an empty hit set the Router must still dispatch the stripped tail to the live
        // shard (so a global aggregate can produce one zero row). The test catalog has no real
        // graph canister, so dispatch fails; the important contract is that it is attempted rather
        // than short-circuited to row_count_only(0).
        assert!(
            result.is_err(),
            "leading SEARCH with empty hits must reach graph dispatch: {result:?}"
        );
    }

    #[test]
    fn try_execute_gql_search_leading_stale_only_hits_reaches_graph_dispatch() {
        let (store, _admin, graph_id) = catalog_test_support::setup_with_shard(ShardId::new(0));
        register_vector_index_for_test(&store, graph_id, VectorMetric::L2Squared);
        let stale_hit = VectorSearchHit {
            subject: VectorSubject::Vertex {
                shard_id: ShardId::new(42),
                vertex_id: 7,
            },
            distance: 1.0,
            passage: 0,
        };
        let (count, mock) = vector_search_counter(vec![stale_hit]);
        let plan = search_plan_with_output(SearchOutputKind::Distance, "distance");
        let result = pollster::block_on(try_execute_gql_search(
            SearchEntry {
                plan: &plan,
                graph_id,
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &RouterGraphStats::from_catalog(
                    graph_id,
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                ),
                store: &store,
                caller: Principal::anonymous(),
            },
            mock,
        ));
        assert_eq!(
            count.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "vector_search must be invoked exactly once"
        );
        // A hit for a shard outside the live topology is an empty live relation. The Router must
        // still dispatch an empty seed to shard 0 so an aggregate tail can run. This fixture has no
        // real graph canister, so reaching dispatch is observed as an error rather than a result.
        assert!(
            result.is_err(),
            "leading SEARCH with only stale hits must reach graph dispatch: {result:?}"
        );
    }

    #[test]
    fn build_search_seeds_converts_cosine_raw_to_score() {
        let hits = vec![VectorSearchHit {
            subject: VectorSubject::Vertex {
                shard_id: ShardId::new(0),
                vertex_id: 7,
            },
            distance: 0.25f32,
            passage: 0,
        }];
        let by_shard = seeds_from_hits("d", "similarity", &[], &hits, VectorMetric::Cosine)
            .expect("build seeds");
        let row = &by_shard[&ShardId::new(0)].rows[0];
        assert_eq!(row.float64_bindings[0].value, 0.75f64, "score = 1 - raw");
        assert_eq!(row.float64_bindings[0].variable, "similarity");
    }

    #[test]
    fn build_search_seeds_rejects_non_finite_distance_for_l2() {
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let hits = vec![VectorSearchHit {
                subject: VectorSubject::Vertex {
                    shard_id: ShardId::new(0),
                    vertex_id: 7,
                },
                distance: bad,
                passage: 0,
            }];
            let err = seeds_from_hits("d", "distance", &[], &hits, VectorMetric::L2Squared)
                .expect_err("non-finite distance must fail");
            assert!(
                err.to_string()
                    .contains("distance conversion produced a non-finite value"),
                "unexpected error for {bad}: {err}"
            );
        }
    }

    #[test]
    fn build_search_seeds_rejects_non_finite_score_for_cosine() {
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let hits = vec![VectorSearchHit {
                subject: VectorSubject::Vertex {
                    shard_id: ShardId::new(0),
                    vertex_id: 7,
                },
                distance: bad,
                passage: 0,
            }];
            let err = seeds_from_hits("d", "similarity", &[], &hits, VectorMetric::Cosine)
                .expect_err("non-finite score must fail");
            assert!(
                err.to_string()
                    .contains("score conversion produced a non-finite value"),
                "unexpected error for {bad}: {err}"
            );
        }
    }

    // --- ADR 0034: non-leading SEARCH classification and resolved relation tests ---

    #[test]
    fn resolve_anchor_subject_decodes_encoded_element_id() {
        use crate::facade::stable::ROUTER_GRAPH_RUNTIME_CONFIG;
        use crate::facade::stable::memory::GraphRuntimeConfig;
        use gleaph_graph_kernel::federation::{
            ElementIdEncodingKey, GlobalVertexId, encode_global_vertex_id,
        };

        let store = RouterStore::new();
        store.init_from_args(&crate::init::RouterInitArgs {
            issuing_principal: Principal::anonymous(),
            initial_admins: vec![],
            provision_canister: None,
        });
        let graph_id = GraphId::from_raw(987_654);
        let key = ElementIdEncodingKey::host_test_fixture();
        ROUTER_GRAPH_RUNTIME_CONFIG.with_borrow_mut(|configs| {
            configs.insert(
                graph_id,
                GraphRuntimeConfig::with_element_id_encoding_key(key),
            );
        });
        let encoded =
            encode_global_vertex_id(&key, GlobalVertexId::new(ShardId::new(3), 42.into()));
        let expr = Expr::new(ExprKind::PropertyAccess {
            expr: Box::new(param_expr("$anchor")),
            property: "embedding".into(),
        });
        let params = BTreeMap::from([("anchor".to_string(), Value::Bytes(encoded.0.to_vec()))]);

        let subject = resolve_anchor_subject(&expr, &params, graph_id, &store)
            .expect("decode")
            .expect("anchor source");
        assert_eq!(
            subject,
            VectorSubject::Vertex {
                shard_id: ShardId::new(3),
                vertex_id: 42,
            }
        );
    }

    #[test]
    fn analyze_search_shape_classifies_leading_prefix() {
        let store = RouterStore::new();
        store.init_from_args(&crate::init::RouterInitArgs {
            issuing_principal: Principal::anonymous(),
            initial_admins: vec![],
            provision_canister: None,
        });
        let plan = search_plan_with_distance();
        let position =
            analyze_search_shape(&plan, GraphId::from_raw(0), &store).expect("leading shape");
        assert!(matches!(position, SearchPosition::Leading(_)));
    }

    #[test]
    fn analyze_search_shape_classifies_non_leading_position() {
        let store = RouterStore::new();
        store.init_from_args(&crate::init::RouterInitArgs {
            issuing_principal: Principal::anonymous(),
            initial_admins: vec![],
            provision_canister: None,
        });
        let plan = non_leading_search_plan_with_distance();
        let position =
            analyze_search_shape(&plan, GraphId::from_raw(0), &store).expect("non-leading shape");
        assert!(matches!(position, SearchPosition::NonLeading(_)));
    }

    #[test]
    fn analyze_search_shape_rejects_search_without_preceding_or_following_ops() {
        let store = RouterStore::new();
        store.init_from_args(&crate::init::RouterInitArgs {
            issuing_principal: Principal::anonymous(),
            initial_admins: vec![],
            provision_canister: None,
        });
        // Search is the only op.
        let plan = PhysicalPlan::from_ops(vec![PlanOp::Search {
            binding: "d".into(),
            provider: SearchProviderPlan::VectorIndex {
                text: None,
                index_name: vec!["doc_vec".into()],
                query: bytes_expr(vec![1, 2, 3]),
                limit: Expr::int(10),
                filter: None,
                expand: None,
                rerank: None,
            },
            output: SearchOutputPlan {
                kind: SearchOutputKind::Distance,
                alias: "distance".into(),
            },
        }]);
        let err =
            analyze_search_shape(&plan, GraphId::from_raw(0), &store).expect_err("lone Search");
        assert!(
            err.to_string()
                .contains("both preceding and following operators"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn analyze_search_shape_rejects_multiple_top_level_searches() {
        let store = RouterStore::new();
        store.init_from_args(&crate::init::RouterInitArgs {
            issuing_principal: Principal::anonymous(),
            initial_admins: vec![],
            provision_canister: None,
        });
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::Search {
                binding: "d".into(),
                provider: SearchProviderPlan::VectorIndex {
                    text: None,
                    index_name: vec!["doc_vec".into()],
                    query: bytes_expr(vec![1, 2, 3]),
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
            PlanOp::Search {
                binding: "d2".into(),
                provider: SearchProviderPlan::VectorIndex {
                    text: None,
                    index_name: vec!["doc_vec".into()],
                    query: bytes_expr(vec![1, 2, 3]),
                    limit: Expr::int(10),
                    filter: None,
                    expand: None,
                    rerank: None,
                },
                output: SearchOutputPlan {
                    kind: SearchOutputKind::Distance,
                    alias: "distance2".into(),
                },
            },
        ]);
        let err = analyze_search_shape(&plan, GraphId::from_raw(0), &store)
            .expect_err("multiple searches");
        assert!(
            err.to_string().contains("not be nested or repeated"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn analyze_search_shape_rejects_nested_search() {
        let store = RouterStore::new();
        store.init_from_args(&crate::init::RouterInitArgs {
            issuing_principal: Principal::anonymous(),
            initial_admins: vec![],
            provision_canister: None,
        });
        let inner = PhysicalPlan::from_ops(vec![PlanOp::Search {
            binding: "d".into(),
            provider: SearchProviderPlan::VectorIndex {
                text: None,
                index_name: vec!["doc_vec".into()],
                query: bytes_expr(vec![1, 2, 3]),
                limit: Expr::int(10),
                filter: None,
                expand: None,
                rerank: None,
            },
            output: SearchOutputPlan {
                kind: SearchOutputKind::Distance,
                alias: "distance".into(),
            },
        }]);
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::NodeScan {
                variable: "a".into(),
                label: Some("Author".into()),
                property_projection: None,
            },
            PlanOp::OptionalMatch {
                sub_plan: inner.ops().to_vec(),
            },
            PlanOp::Project {
                columns: vec![],
                distinct: false,
            },
        ]);
        let err =
            analyze_search_shape(&plan, GraphId::from_raw(0), &store).expect_err("nested search");
        assert!(
            err.to_string().contains("not be nested or repeated"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn build_resolved_search_wires_skips_non_live_shard_hits() {
        let hits = vec![
            VectorSearchHit {
                subject: VectorSubject::Vertex {
                    shard_id: ShardId::new(0),
                    vertex_id: 7,
                },
                distance: 1.25f32,
                passage: 0,
            },
            VectorSearchHit {
                subject: VectorSubject::Vertex {
                    shard_id: ShardId::new(42),
                    vertex_id: 8,
                },
                distance: 2.25f32,
                passage: 0,
            },
        ];
        let (store, _admin, graph_id) = catalog_test_support::setup_with_shard(ShardId::new(0));
        let by_shard = wires_from_hits(
            "d",
            "distance",
            &hits,
            VectorMetric::L2Squared,
            graph_id,
            &store,
        )
        .expect("build resolved wires");
        assert_eq!(
            by_shard.len(),
            1,
            "only live shards are included; non-live hits are ignored"
        );
        let wire = by_shard.get(&ShardId::new(0)).expect("shard 0 wire");
        assert_eq!(wire.vertex_hits.len(), 1);
        assert_eq!(wire.vertex_hits[0].local_vertex_id, 7);
    }

    #[test]
    fn build_resolved_search_wires_groups_hits_by_shard() {
        let hits = vec![VectorSearchHit {
            subject: VectorSubject::Vertex {
                shard_id: ShardId::new(0),
                vertex_id: 7,
            },
            distance: 1.25f32,
            passage: 0,
        }];
        let (store, _admin, graph_id) = catalog_test_support::setup_with_shard(ShardId::new(0));
        let by_shard = wires_from_hits(
            "d",
            "distance",
            &hits,
            VectorMetric::L2Squared,
            graph_id,
            &store,
        )
        .expect("build resolved wires");
        assert_eq!(
            by_shard.len(),
            1,
            "only the registered live shard is included"
        );
        let wire = by_shard.get(&ShardId::new(0)).expect("shard 0 wire");
        assert_eq!(wire.binding, "d");
        assert_eq!(wire.output_alias, "distance");
        assert_eq!(wire.vertex_hits.len(), 1);
        assert_eq!(wire.vertex_hits[0].local_vertex_id, 7);
        assert_eq!(wire.vertex_hits[0].value, 1.25f64);
    }

    #[test]
    fn build_resolved_search_wires_rejects_duplicate_subject() {
        let hits = vec![
            VectorSearchHit {
                subject: VectorSubject::Vertex {
                    shard_id: ShardId::new(0),
                    vertex_id: 7,
                },
                distance: 1.0f32,
                passage: 0,
            },
            VectorSearchHit {
                subject: VectorSubject::Vertex {
                    shard_id: ShardId::new(0),
                    vertex_id: 7,
                },
                distance: 2.0f32,
                passage: 0,
            },
        ];
        let (store, _admin, graph_id) = catalog_test_support::setup_with_shard(ShardId::new(0));
        let err = wires_from_hits(
            "d",
            "distance",
            &hits,
            VectorMetric::L2Squared,
            graph_id,
            &store,
        )
        .expect_err("duplicate hit");
        assert!(
            err.to_string().contains("duplicate vector search hit"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn build_resolved_search_wires_rejects_non_finite_value() {
        let hits = vec![VectorSearchHit {
            subject: VectorSubject::Vertex {
                shard_id: ShardId::new(0),
                vertex_id: 7,
            },
            distance: f32::NAN,
            passage: 0,
        }];
        let (store, _admin, graph_id) = catalog_test_support::setup_with_shard(ShardId::new(0));
        let err = wires_from_hits(
            "d",
            "distance",
            &hits,
            VectorMetric::L2Squared,
            graph_id,
            &store,
        )
        .expect_err("non-finite value");
        assert!(
            err.to_string().contains("non-finite value"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn score_parts_report_the_window_and_every_passage_instead_of_rows() {
        let (store, _admin, graph_id) = catalog_test_support::setup_with_shard(ShardId::new(0));
        let name_id = embedding_name_catalog::intern_embedding_name(graph_id, "doc_vec").unwrap();
        let index_name_id = index_name_catalog::intern_index_name(graph_id, "doc_vec").unwrap();
        vector_index_catalog::register_vector_index(
            graph_id,
            crate::facade::stable::vector_index_catalog::VectorIndexDefinition {
                index_id: 1,
                index_name_id,
                embedding_name_id: name_id,
                labels: vec![gleaph_graph_kernel::entry::VertexLabelId::from_raw(1)],
                kind: VectorIndexKind::IvfFlat,
                metric: VectorMetric::L2Squared,
                encoding: VectorEncoding::F32,
                dims: 3,
                model: Some(EmbeddingModelId::BekkoEmbeddingV1A8m),
                target: Some(vector_index_catalog::VectorIndexTarget {
                    canister: Principal::from_slice(&[9]),
                }),
                search_weights: gleaph_graph_kernel::search_weights::SearchWeights::default(),
                late: Some(gleaph_graph_kernel::vector_index::LateFormat::Residual2Dims64Cap128),
                source: Some("body".into()),
            },
            false,
        )
        .unwrap();
        vector_index_catalog::set_vector_index_activation_state_for_test(
            graph_id,
            1,
            vector_index_catalog::VectorIndexActivationState::Registered,
        )
        .unwrap();
        let mut plan = search_plan_with_distance();
        if let PlanOp::Search {
            provider: SearchProviderPlan::VectorIndex { query, rerank, .. },
            output,
            ..
        } = &mut plan.ops_mut()[1]
        {
            *query = bytes_expr(vec![0; 12]);
            *rerank = Some(Box::new(leaph_gql_planner::plan::SearchRerankPlan {
                query: Expr::new(ExprKind::Literal(Value::Text("kobe".into()))),
                property: "body".into(),
                weight: None,
            }));
            output.kind = SearchOutputKind::Score;
            output.alias = "s".into();
        }
        let vertex = |vertex_id| VectorSubject::Vertex {
            shard_id: ShardId::new(0),
            vertex_id,
        };
        let hits: Vec<VectorSearchHit> = [(7, 0.5), (8, 1.5)]
            .into_iter()
            .map(|(id, distance)| VectorSearchHit {
                subject: vertex(id),
                distance,
                passage: 0,
            })
            .collect();
        let (_, vector_search) = vector_search_counter(hits);
        let asked = std::cell::RefCell::new(None);
        let request = ScorePartsRequest::new(SearchWeightsPatch::default());
        let result = pollster::block_on(try_execute_gql_search_with_query_vector(
            SearchEntry {
                plan: &plan,
                graph_id,
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &RouterGraphStats::from_catalog(
                    graph_id,
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                ),
                store: &store,
                caller: Principal::anonymous(),
            },
            vector_search,
            |_| std::future::ready(Ok(None)),
            |_| std::future::ready(Ok(Vec::new())),
            |request: LateRerankRequest| {
                let scores = request
                    .subjects
                    .iter()
                    .map(|subject| match subject_key(*subject).1 {
                        7 => vec![0.25, 0.75],
                        _ => vec![],
                    })
                    .collect();
                asked.replace(Some((request.subjects, request.passages)));
                std::future::ready(Ok(scores))
            },
            SearchOutput::ScoreParts(&request),
        ))
        .expect("parts")
        .expect("a search");
        // No rows were read: the test catalog has no graph canister to read them from.
        assert_eq!(result.row_count, 0);
        assert_eq!(
            asked.into_inner(),
            Some((vec![vertex(7), vertex(8)], PARTS_MAX_PASSAGES)),
            "every window vertex, at the most passages a tuning can choose"
        );
        let parts = request.into_parts().expect("parts collected");
        let key = store.graph_element_id_encoding_key(graph_id).unwrap();
        let element = |id: u32| {
            gleaph_graph_kernel::federation::encode_global_vertex_id(
                &key,
                gleaph_graph_kernel::federation::GlobalVertexId::new(ShardId::new(0), id.into()),
            )
            .0
            .to_vec()
        };
        assert_eq!(parts.index_name, "doc_vec");
        assert_eq!(parts.limit, 10);
        assert_eq!(parts.metric, VectorMetric::L2Squared);
        assert_eq!(parts.vertices, vec![element(7), element(8)]);
        assert_eq!(
            parts.vector,
            vec![
                VectorPart {
                    vertex: 0,
                    distance: 0.5
                },
                VectorPart {
                    vertex: 1,
                    distance: 1.5
                },
            ]
        );
        assert_eq!(parts.text, None);
        assert_eq!(parts.expand, None);
        assert_eq!(
            parts.late,
            Some(LateParts {
                passages: PARTS_MAX_PASSAGES,
                hits: vec![
                    LatePart {
                        vertex: 0,
                        passages: vec![0.25, 0.75],
                    },
                    LatePart {
                        vertex: 1,
                        passages: vec![],
                    },
                ],
            })
        );
        assert_eq!(parts.ranking(parts.weights), vec![0, 1]);
    }

    /// The Router's order of a first round, as the rows path ranks it.
    fn router_order(
        hits: &[VectorSearchHit],
        text: Option<(&[TextCandidate], SearchFusion)>,
        metric: VectorMetric,
        weights: gleaph_graph_kernel::search_weights::SearchWeights,
        late: Option<&BTreeMap<VectorSubject, Vec<f32>>>,
        top_k: u32,
    ) -> Vec<VectorSubject> {
        let (candidates, lower_is_better) = match text {
            None => (
                vector_candidates(hits, metric).unwrap(),
                metric.output_shape() == VectorOutputShape::Distance,
            ),
            Some((text, fusion)) => (
                hybrid_candidates(
                    hits,
                    text,
                    fusion,
                    HybridWeights::defaults(fusion, weights.text_share()),
                ),
                false,
            ),
        };
        let window = window_goodness(&candidates, top_k, lower_is_better);
        match late {
            None => window.into_iter().map(|(subject, _)| subject).collect(),
            Some(late) => {
                let passages = usize::from(weights.rerank_passages().get());
                let best: Vec<Option<f32>> = window
                    .iter()
                    .map(|(subject, _)| {
                        late.get(subject)
                            .and_then(|scores| best_passage(scores, passages))
                    })
                    .collect();
                mix_rerank(&window, &best, weights.rerank_weight().get())
                    .into_iter()
                    .map(|fused| fused.key)
                    .collect()
            }
        }
    }

    #[test]
    fn score_parts_rank_every_weight_as_the_router_ranks_rows() {
        use gleaph_graph_kernel::search_weights::{
            RerankPassages, RerankWeight, SearchWeights, TextShare,
        };
        let vertex = |shard: u32, vertex_id| VectorSubject::Vertex {
            shard_id: ShardId::new(shard),
            vertex_id,
        };
        // Equal distances and equal BM25 scores so that ties fall to the vertex order.
        let hits: Vec<VectorSearchHit> = [
            (vertex(0, 5), 0.1),
            (vertex(0, 3), 0.2),
            (vertex(1, 2), 0.2),
            (vertex(0, 9), 0.35),
            (vertex(0, 1), 0.9),
        ]
        .into_iter()
        .map(|(subject, distance)| VectorSearchHit {
            subject,
            distance,
            passage: 0,
        })
        .collect();
        let text: Vec<TextCandidate> = [(vertex(0, 9), 10), (vertex(0, 4), 10), (vertex(0, 3), 7)]
            .into_iter()
            .map(|(subject, score)| TextCandidate { subject, score })
            .collect();
        let late: BTreeMap<VectorSubject, Vec<f32>> = [
            (vertex(0, 5), vec![0.2, 0.9]),
            (vertex(0, 3), vec![0.6, 0.1, 0.3]),
            (vertex(1, 2), vec![]),
            (vertex(0, 9), vec![0.5]),
            (vertex(0, 4), vec![0.4, 0.95]),
            (vertex(0, 1), vec![0.7]),
        ]
        .into_iter()
        .collect();

        let mut subjects: Vec<VectorSubject> = late.keys().copied().collect();
        subjects.sort_unstable();
        let index = |subject: VectorSubject| {
            PartsVertex::try_from(subjects.binary_search(&subject).unwrap()).unwrap()
        };
        let parts = |metric, fusion: Option<PartsFusion>, reranked: bool| SearchScoreParts {
            index_name: "doc_vec".into(),
            weights: SearchWeights::default(),
            tuned: None,
            model_image: None,
            limit: 3,
            metric,
            vertices: subjects
                .iter()
                .map(|s| vec![subject_key(*s).1 as u8])
                .collect(),
            vector: hits
                .iter()
                .map(|hit| VectorPart {
                    vertex: index(hit.subject),
                    distance: hit.distance,
                })
                .collect(),
            text: fusion.map(|fusion| TextParts {
                fusion,
                hits: text
                    .iter()
                    .map(|hit| TextPart {
                        vertex: index(hit.subject),
                        score: hit.score,
                    })
                    .collect(),
            }),
            late: reranked.then(|| LateParts {
                passages: 4,
                hits: late
                    .iter()
                    .map(|(subject, passages)| LatePart {
                        vertex: index(*subject),
                        passages: passages.clone(),
                    })
                    .collect(),
            }),
            expand: None,
        };

        for metric in [VectorMetric::L2Squared, VectorMetric::Cosine] {
            for fusion in [None, Some(SearchFusion::Score), Some(SearchFusion::Rank)] {
                for reranked in [false, true] {
                    for share in [0.05, 0.3, 0.5, 0.95] {
                        for (beta, passages) in [(0.0, 1), (0.5, 2), (0.8, 1), (1.0, 4)] {
                            let patch = SearchWeightsPatch {
                                text_share: TextShare::new(share),
                                rerank_weight: RerankWeight::new(beta),
                                rerank_passages: RerankPassages::new(passages),
                                ..SearchWeightsPatch::default()
                            };
                            let weights = SearchWeights::default().patched(&patch);
                            let parts = parts(
                                metric,
                                fusion.map(|fusion| match fusion {
                                    SearchFusion::Score => PartsFusion::Score,
                                    SearchFusion::Rank => PartsFusion::Rank,
                                }),
                                reranked,
                            );
                            let expected = router_order(
                                &hits,
                                fusion.map(|fusion| (text.as_slice(), fusion)),
                                metric,
                                weights,
                                reranked.then_some(&late),
                                parts.limit,
                            );
                            let ranked: Vec<VectorSubject> = parts
                                .ranking(weights)
                                .into_iter()
                                .map(|vertex| subjects[vertex as usize])
                                .collect();
                            assert_eq!(
                                ranked, expected,
                                "{metric:?} {fusion:?} rerank {reranked} share {share} \
                                 beta {beta} passages {passages}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn try_execute_gql_search_invokes_vector_search_once_for_non_leading() {
        let (store, _admin, graph_id) = catalog_test_support::setup_with_shard(ShardId::new(0));
        register_vector_index_for_test(&store, graph_id, VectorMetric::L2Squared);
        let plan = non_leading_search_plan_with_distance();
        let hits = vec![VectorSearchHit {
            subject: VectorSubject::Vertex {
                shard_id: ShardId::new(0),
                vertex_id: 7,
            },
            distance: 1.25f32,
            passage: 0,
        }];
        let (count, mock) = vector_search_counter(hits);
        let result = pollster::block_on(try_execute_gql_search(
            SearchEntry {
                plan: &plan,
                graph_id,
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &RouterGraphStats::from_catalog(
                    graph_id,
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                ),
                store: &store,
                caller: Principal::anonymous(),
            },
            mock,
        ));
        assert_eq!(
            count.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "vector_search must be invoked exactly once"
        );
        // Dispatch fails because the test catalog has no registered graph canister, but the
        // one-call invariant is the contract under test here.
        assert!(
            result.is_err(),
            "non-leading SEARCH must reach dispatch: {result:?}"
        );
    }

    #[test]
    fn try_execute_gql_search_non_leading_rejects_dml_tail() {
        let store = RouterStore::new();
        store.init_from_args(&crate::init::RouterInitArgs {
            issuing_principal: Principal::anonymous(),
            initial_admins: vec![],
            provision_canister: None,
        });
        let mut plan = non_leading_search_plan_with_distance();
        plan.ops_mut().push(PlanOp::InsertVertex {
            variable: Some("n".into()),
            labels: vec!["Doc".into()],
            properties: vec![],
        });
        let result = pollster::block_on(try_execute_gql_search(
            SearchEntry {
                plan: &plan,
                graph_id: GraphId::from_raw(0),
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &RouterGraphStats::from_catalog(
                    GraphId::from_raw(0),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                ),
                store: &store,
                caller: Principal::anonymous(),
            },
            vector_search_unreachable(),
        ));
        let err = result.expect_err("DML tail must fail");
        assert!(
            err.to_string()
                .contains("cannot be followed by mutation operators"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn try_execute_gql_search_non_leading_rejects_score_on_l2() {
        let (store, _admin, graph_id) = catalog_test_support::setup();
        register_vector_index_for_test(&store, graph_id, VectorMetric::L2Squared);
        let plan = non_leading_search_plan_with_score();
        let result = pollster::block_on(try_execute_gql_search(
            SearchEntry {
                plan: &plan,
                graph_id,
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &RouterGraphStats::from_catalog(
                    graph_id,
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                ),
                store: &store,
                caller: Principal::anonymous(),
            },
            vector_search_unreachable(),
        ));
        let err = result.expect_err("SCORE AS on L2Squared must fail");
        assert!(
            err.to_string().contains("not supported for metric"),
            "unexpected error: {err}"
        );
    }

    // --- ADR 0034: filtered SEARCH classification and validation tests ---

    fn filter_eq_expr(property: &str, value: Value) -> Expr {
        Expr::new(ExprKind::Compare {
            left: Box::new(Expr::new(ExprKind::PropertyAccess {
                expr: Box::new(Expr::new(ExprKind::Variable("d".to_string()))),
                property: property.to_string(),
            })),
            op: leaph_gql::ast::CmpOp::Eq,
            right: Box::new(Expr::new(ExprKind::Literal(value))),
        })
    }
    fn filter_and_expr(left: Expr, right: Expr) -> Expr {
        Expr::new(ExprKind::And(Box::new(left), Box::new(right)))
    }
    fn filter_range_expr(property: &str, op: leaph_gql::ast::CmpOp, value: Value) -> Expr {
        Expr::new(ExprKind::Compare {
            left: Box::new(Expr::new(ExprKind::PropertyAccess {
                expr: Box::new(Expr::new(ExprKind::Variable("d".to_string()))),
                property: property.to_string(),
            })),
            op,
            right: Box::new(Expr::new(ExprKind::Literal(value))),
        })
    }

    fn search_plan_with_filter(filter: Expr) -> PhysicalPlan {
        PhysicalPlan::from_ops(vec![
            PlanOp::NodeScan {
                variable: "d".into(),
                label: Some("Document".into()),
                property_projection: None,
            },
            PlanOp::Search {
                binding: "d".into(),
                provider: SearchProviderPlan::VectorIndex {
                    text: None,
                    index_name: vec!["doc_vec".into()],
                    query: bytes_expr(vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]),
                    limit: Expr::int(10),
                    filter: Some(filter),
                    expand: None,
                    rerank: None,
                },
                output: SearchOutputPlan {
                    kind: SearchOutputKind::Distance,
                    alias: "distance".into(),
                },
            },
            PlanOp::Project {
                columns: vec![],
                distinct: false,
            },
        ])
    }

    fn filter_or_expr(left: Expr, right: Expr) -> Expr {
        Expr::new(ExprKind::Or(Box::new(left), Box::new(right)))
    }
    fn filter_or_n(exprs: Vec<Expr>) -> Expr {
        assert!(exprs.len() >= 2);
        let mut expr = filter_or_expr(exprs[0].clone(), exprs[1].clone());
        for e in exprs.into_iter().skip(2) {
            expr = filter_or_expr(expr, e);
        }
        expr
    }

    #[test]
    fn extract_search_filter_classifies_equality_disjunction() {
        let filter = filter_or_expr(
            filter_eq_expr("category", Value::Int64(1)),
            filter_eq_expr("category", Value::Int64(2)),
        );
        let f = extract_search_filter("d", &filter).expect("equality disjunction");
        match f {
            SearchFilter::Disjunction(arms) => {
                assert_eq!(arms.len(), 2);
                let names: Vec<&str> = arms
                    .iter()
                    .map(|a| match a {
                        SearchFilterDisjunctionArm::Equality(a) => a.property_name.as_str(),
                        SearchFilterDisjunctionArm::Range(_) => panic!("expected equality arm"),
                    })
                    .collect();
                assert_eq!(names, vec!["category", "category"]);
            }
            _ => panic!("expected Disjunction"),
        }
    }

    #[test]
    fn extract_search_filter_accepts_disjunction_across_properties() {
        let filter = filter_or_expr(
            filter_eq_expr("category", Value::Int64(1)),
            filter_eq_expr("tenant", Value::Int64(2)),
        );
        match extract_search_filter("d", &filter).expect("cross-property OR must be accepted") {
            SearchFilter::Disjunction(arms) => {
                assert_eq!(arms.len(), 2);
                let names: Vec<&str> = arms
                    .iter()
                    .map(|a| match a {
                        SearchFilterDisjunctionArm::Equality(a) => a.property_name.as_str(),
                        SearchFilterDisjunctionArm::Range(_) => panic!("expected equality arm"),
                    })
                    .collect();
                assert_eq!(names, vec!["category", "tenant"]);
            }
            other => panic!("expected Disjunction, got {other:?}"),
        }
    }

    #[test]
    fn extract_search_filter_classifies_mixed_equality_range_disjunction() {
        let filter = filter_or_expr(
            filter_eq_expr("category", Value::Int64(1)),
            filter_range_expr("price", leaph_gql::ast::CmpOp::Ge, Value::Int64(10)),
        );
        let f = extract_search_filter("d", &filter).expect("mixed OR must be accepted");
        match f {
            SearchFilter::Disjunction(arms) => {
                assert_eq!(arms.len(), 2);
                assert!(matches!(arms[0], SearchFilterDisjunctionArm::Equality(_)));
                assert!(matches!(arms[1], SearchFilterDisjunctionArm::Range(_)));
            }
            _ => panic!("expected Disjunction"),
        }
    }

    #[test]
    fn extract_search_filter_single_equality_remains_conjunction() {
        // A single equality leaf is not classified as a disjunction.
        let filter = filter_eq_expr("category", Value::Int64(1));
        let f = extract_search_filter("d", &filter).expect("single equality");
        assert!(
            matches!(f, SearchFilter::Equality(_)),
            "single equality must remain SearchFilter::Equality"
        );
    }

    #[test]
    fn extract_search_filter_classifies_same_property_range_disjunction() {
        let filter = filter_or_expr(
            filter_range_expr("price", leaph_gql::ast::CmpOp::Lt, Value::Int64(10)),
            filter_range_expr("price", leaph_gql::ast::CmpOp::Ge, Value::Int64(50)),
        );
        let f = extract_search_filter("d", &filter).expect("range disjunction");
        match f {
            SearchFilter::Disjunction(arms) => {
                assert_eq!(arms.len(), 2);
                assert!(
                    arms.iter()
                        .all(|a| matches!(a, SearchFilterDisjunctionArm::Range(_)))
                );
            }
            _ => panic!("expected Disjunction"),
        }
    }

    #[test]
    fn extract_search_filter_classifies_cross_property_range_disjunction() {
        let filter = filter_or_expr(
            filter_range_expr("price", leaph_gql::ast::CmpOp::Lt, Value::Int64(10)),
            filter_range_expr("rating", leaph_gql::ast::CmpOp::Ge, Value::Int64(4)),
        );
        let f = extract_search_filter("d", &filter).expect("cross-property range disjunction");
        match f {
            SearchFilter::Disjunction(arms) => {
                assert_eq!(arms.len(), 2);
                let names: Vec<&str> = arms
                    .iter()
                    .map(|a| match a {
                        SearchFilterDisjunctionArm::Range(r) => r.property_name.as_str(),
                        SearchFilterDisjunctionArm::Equality(_) => panic!("expected range arm"),
                    })
                    .collect();
                assert_eq!(names, vec!["price", "rating"]);
            }
            _ => panic!("expected Disjunction"),
        }
    }

    #[test]
    fn extract_search_filter_classifies_heterogeneous_disjunction() {
        let filter = filter_or_expr(
            filter_eq_expr("category", Value::Int64(1)),
            filter_range_expr("price", leaph_gql::ast::CmpOp::Lt, Value::Int64(10)),
        );
        let f = extract_search_filter("d", &filter).expect("heterogeneous disjunction");
        match f {
            SearchFilter::Disjunction(arms) => {
                assert_eq!(arms.len(), 2);
                assert!(matches!(arms[0], SearchFilterDisjunctionArm::Equality(_)));
                assert!(matches!(arms[1], SearchFilterDisjunctionArm::Range(_)));
            }
            _ => panic!("expected Disjunction"),
        }
    }

    #[test]
    fn extract_search_filter_classifies_heterogeneous_disjunction_range_first() {
        let filter = filter_or_expr(
            filter_range_expr("price", leaph_gql::ast::CmpOp::Ge, Value::Int64(10)),
            filter_eq_expr("category", Value::Int64(1)),
        );
        let f = extract_search_filter("d", &filter).expect("heterogeneous disjunction range first");
        match f {
            SearchFilter::Disjunction(arms) => {
                assert_eq!(arms.len(), 2);
                assert!(matches!(arms[0], SearchFilterDisjunctionArm::Range(_)));
                assert!(matches!(arms[1], SearchFilterDisjunctionArm::Equality(_)));
            }
            _ => panic!("expected Disjunction"),
        }
    }

    #[test]
    fn extract_search_filter_accepts_nine_arm_disjunction() {
        let arms: Vec<Expr> = (0..9)
            .map(|i| {
                if i % 2 == 0 {
                    filter_eq_expr("category", Value::Int64(i))
                } else {
                    filter_range_expr("price", leaph_gql::ast::CmpOp::Ge, Value::Int64(i))
                }
            })
            .collect();
        let filter = filter_or_n(arms);
        let f = extract_search_filter("d", &filter)
            .expect("nine-arm disjunction must be accepted below the 16-arm bound");
        assert!(
            matches!(f, SearchFilter::Disjunction(ref extracted) if extracted.len() == 9),
            "expected Disjunction with nine arms"
        );
    }

    #[test]
    fn extract_search_filter_accepts_sixteen_arm_heterogeneous_disjunction() {
        let arms: Vec<Expr> = (0..16)
            .map(|i| {
                if i % 2 == 0 {
                    filter_eq_expr("category", Value::Int64(i))
                } else {
                    filter_range_expr("price", leaph_gql::ast::CmpOp::Ge, Value::Int64(i))
                }
            })
            .collect();
        let filter = filter_or_n(arms);
        let f = extract_search_filter("d", &filter)
            .expect("sixteen-arm heterogeneous disjunction must be accepted at the bound");
        let extracted = match f {
            SearchFilter::Disjunction(arms) => arms,
            _ => panic!("expected Disjunction"),
        };
        assert_eq!(extracted.len(), 16);
        let equalities = extracted
            .iter()
            .filter(|a| matches!(a, SearchFilterDisjunctionArm::Equality(_)))
            .count();
        let ranges = extracted
            .iter()
            .filter(|a| matches!(a, SearchFilterDisjunctionArm::Range(_)))
            .count();
        assert_eq!(equalities, 8);
        assert_eq!(ranges, 8);
    }

    #[test]
    fn extract_search_filter_accepts_sixteen_arm_range_disjunction() {
        let arms: Vec<Expr> = (0..16)
            .map(|i| filter_range_expr("price", leaph_gql::ast::CmpOp::Ge, Value::Int64(i)))
            .collect();
        let filter = filter_or_n(arms);
        let f = extract_search_filter("d", &filter)
            .expect("sixteen-arm range disjunction must be accepted at the bound");
        let extracted = match f {
            SearchFilter::Disjunction(arms) => arms,
            _ => panic!("expected Disjunction"),
        };
        assert_eq!(extracted.len(), 16);
        assert!(
            extracted
                .iter()
                .all(|a| matches!(a, SearchFilterDisjunctionArm::Range(_))),
            "all sixteen arms must be range arms"
        );
    }

    #[test]
    fn extract_search_filter_rejects_seventeen_arm_disjunction() {
        let arms: Vec<Expr> = (0..17)
            .map(|i| {
                if i % 2 == 0 {
                    filter_eq_expr("category", Value::Int64(i))
                } else {
                    filter_range_expr("price", leaph_gql::ast::CmpOp::Ge, Value::Int64(i))
                }
            })
            .collect();
        let filter = filter_or_n(arms);
        let err = extract_search_filter("d", &filter)
            .expect_err("seventeen-arm disjunction must be rejected");
        assert!(
            err.to_string().contains("disjunction supports at most")
                && err.to_string().contains("at most 16"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn extract_search_filter_single_range_remains_conjunction() {
        let filter = filter_range_expr("price", leaph_gql::ast::CmpOp::Lt, Value::Int64(10));
        let f = extract_search_filter("d", &filter).expect("single range");
        assert!(
            matches!(f, SearchFilter::Range(_)),
            "single range must remain SearchFilter::Range"
        );
    }

    #[test]
    fn analyze_search_shape_rejects_range_disjunction_too_many_arms() {
        let (store, admin, graph_id) = catalog_test_support::setup();
        register_vector_index_for_test(&store, graph_id, VectorMetric::L2Squared);
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern label");
        let arms: Vec<Expr> = (0..=MAX_SEARCH_FILTER_DISJUNCTION_ARMS)
            .map(|i| filter_range_expr("price", leaph_gql::ast::CmpOp::Ge, Value::Int64(i as i64)))
            .collect();
        let plan = search_plan_with_filter(filter_or_n(arms));
        let err = analyze_search_shape(&plan, graph_id, &store)
            .expect_err("range disjunction with >MAX arms must fail");
        assert!(
            err.to_string().contains("disjunction supports at most")
                && err.to_string().contains("at most 16"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn analyze_search_shape_rejects_equality_disjunction_too_many_arms() {
        let (store, admin, graph_id) = catalog_test_support::setup();
        register_vector_index_for_test(&store, graph_id, VectorMetric::L2Squared);
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern label");
        let arms: Vec<Expr> = (0..=MAX_SEARCH_FILTER_DISJUNCTION_ARMS)
            .map(|i| filter_eq_expr("category", Value::Int64(i as i64)))
            .collect();
        let plan = search_plan_with_filter(filter_or_n(arms));
        let err = analyze_search_shape(&plan, graph_id, &store)
            .expect_err("disjunction with >MAX arms must fail");
        assert!(
            err.to_string().contains("disjunction supports at most")
                && err.to_string().contains("at most 16"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn extract_search_filter_normalizes_reversed_operands() {
        let filter = Expr::new(ExprKind::Compare {
            left: Box::new(Expr::new(ExprKind::Literal(Value::Text("doc".into())))),
            op: leaph_gql::ast::CmpOp::Eq,
            right: Box::new(Expr::new(ExprKind::PropertyAccess {
                expr: Box::new(Expr::new(ExprKind::Variable("d".to_string()))),
                property: "category".to_string(),
            })),
        });
        let f = extract_search_filter("d", &filter).expect("reversed operands");
        let arms = match f {
            SearchFilter::Equality(arms) => arms,
            _ => panic!("expected equality filter"),
        };
        assert_eq!(arms.len(), 1);
        assert_eq!(arms[0].property_name, "category");
        assert!(matches!(arms[0].value_expr.kind, ExprKind::Literal(_)));
    }

    #[test]
    fn analyze_search_shape_rejects_filtered_leading_without_label() {
        let store = RouterStore::new();
        store.init_from_args(&crate::init::RouterInitArgs {
            issuing_principal: Principal::anonymous(),
            initial_admins: vec![],
            provision_canister: None,
        });
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::NodeScan {
                variable: "d".into(),
                label: None,
                property_projection: None,
            },
            PlanOp::Search {
                binding: "d".into(),
                provider: SearchProviderPlan::VectorIndex {
                    text: None,
                    index_name: vec!["doc_vec".into()],
                    query: bytes_expr(vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]),
                    limit: Expr::int(10),
                    filter: Some(filter_eq_expr("category", Value::Text("doc".into()))),
                    expand: None,
                    rerank: None,
                },
                output: SearchOutputPlan {
                    kind: SearchOutputKind::Distance,
                    alias: "distance".into(),
                },
            },
            PlanOp::Project {
                columns: vec![],
                distinct: false,
            },
        ]);
        let err = analyze_search_shape(&plan, GraphId::from_raw(0), &store)
            .expect_err("filtered search without label");
        assert!(
            err.to_string()
                .contains("requires a labeled leading search"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn try_execute_gql_search_rejects_filtered_non_leading_without_label() {
        let (store, _admin, graph_id) = catalog_test_support::setup();
        register_vector_index_for_test(&store, graph_id, VectorMetric::L2Squared);
        let mut plan = non_leading_search_plan_with_distance();
        if let PlanOp::Search { provider, .. } = &mut plan.ops_mut()[1] {
            let SearchProviderPlan::VectorIndex { filter, .. } = provider;
            *filter = Some(filter_eq_expr("category", Value::Text("doc".into())));
        }
        let result = pollster::block_on(try_execute_gql_search(
            SearchEntry {
                plan: &plan,
                graph_id,
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &RouterGraphStats::from_catalog(
                    graph_id,
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                ),
                store: &store,
                caller: Principal::anonymous(),
            },
            vector_search_unreachable(),
        ));
        let err = result.expect_err("filtered non-leading without label proof must fail");
        assert!(
            err.to_string()
                .contains("requires a statically proved label"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn analyze_search_shape_accepts_non_leading_cross_property_range_disjunction() {
        let (store, admin, graph_id) = catalog_test_support::setup();
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern Document");
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Author")
            .expect("intern Author");
        catalog_test_support::intern_property(&store, admin, catalog_test_support::GRAPH, "price");
        catalog_test_support::intern_property(&store, admin, catalog_test_support::GRAPH, "rating");
        futures::executor::block_on(crate::index_catalog::create_test_property_index(
            graph_id,
            crate::index_ddl::IndexTarget {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "price".into(),
                edge_direction: None,
            },
        ))
        .expect("create price index");
        futures::executor::block_on(crate::index_catalog::create_test_property_index(
            graph_id,
            crate::index_ddl::IndexTarget {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "rating".into(),
                edge_direction: None,
            },
        ))
        .expect("create rating index");

        let filter = filter_or_expr(
            filter_range_expr("price", leaph_gql::ast::CmpOp::Lt, Value::Int64(10)),
            filter_range_expr("rating", leaph_gql::ast::CmpOp::Ge, Value::Int64(4)),
        );
        let plan = non_leading_search_plan_with_node_scan_label_proof(filter);

        let position = analyze_search_shape(&plan, graph_id, &store)
            .expect("non-leading cross-property range disjunction accepted");
        assert!(
            matches!(
                position,
                SearchPosition::NonLeading(SearchShape {
                    filter: Some(SearchFilter::Disjunction(_)),
                    filter_label_id: Some(_),
                    ..
                })
            ),
            "expected filtered non-leading cross-property range disjunction, got {position:?}"
        );
    }

    #[test]
    fn execute_non_leading_cross_property_range_disjunction_rejects_missing_index() {
        let (store, admin, graph_id) = catalog_test_support::setup();
        register_vector_index_for_test(&store, graph_id, VectorMetric::L2Squared);
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern Document");
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Author")
            .expect("intern Author");
        catalog_test_support::intern_property(&store, admin, catalog_test_support::GRAPH, "price");
        catalog_test_support::intern_property(&store, admin, catalog_test_support::GRAPH, "rating");
        // Only "price" gets an active index; "rating" remains unindexed.
        futures::executor::block_on(crate::index_catalog::create_test_property_index(
            graph_id,
            crate::index_ddl::IndexTarget {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "price".into(),
                edge_direction: None,
            },
        ))
        .expect("create price index");

        let filter = filter_or_expr(
            filter_range_expr("price", leaph_gql::ast::CmpOp::Lt, Value::Int64(10)),
            filter_range_expr("rating", leaph_gql::ast::CmpOp::Ge, Value::Int64(4)),
        );
        let plan = non_leading_search_plan_with_node_scan_label_proof(filter);
        let err = pollster::block_on(try_execute_gql_search(
            SearchEntry {
                plan: &plan,
                graph_id,
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &RouterGraphStats::from_catalog(
                    graph_id,
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                ),
                store: &store,
                caller: Principal::anonymous(),
            },
            vector_search_unreachable(),
        ))
        .expect_err("cross-property range disjunction with missing index must fail");
        assert!(
            err.to_string()
                .contains("requires an active vertex property index"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn analyze_search_shape_accepts_non_leading_range_disjunction_with_label_proof() {
        let (store, admin, graph_id) = catalog_test_support::setup();
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern Document");
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Author")
            .expect("intern Author");
        catalog_test_support::intern_property(&store, admin, catalog_test_support::GRAPH, "price");
        futures::executor::block_on(crate::index_catalog::create_test_property_index(
            graph_id,
            crate::index_ddl::IndexTarget {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "price".into(),
                edge_direction: None,
            },
        ))
        .expect("create range index");

        let filter = filter_or_expr(
            filter_range_expr("price", leaph_gql::ast::CmpOp::Lt, Value::Int64(10)),
            filter_range_expr("price", leaph_gql::ast::CmpOp::Ge, Value::Int64(50)),
        );
        let plan = non_leading_search_plan_with_node_scan_label_proof(filter);

        let position = analyze_search_shape(&plan, graph_id, &store)
            .expect("non-leading range disjunction accepted");
        assert!(
            matches!(
                position,
                SearchPosition::NonLeading(SearchShape {
                    filter: Some(SearchFilter::Disjunction(_)),
                    filter_label_id: Some(_),
                    ..
                })
            ),
            "expected filtered non-leading range disjunction, got {position:?}"
        );
    }

    #[test]
    fn analyze_search_shape_rejects_non_leading_range_disjunction_without_label_proof() {
        let (store, _admin, graph_id) = catalog_test_support::setup();
        register_vector_index_for_test(&store, graph_id, VectorMetric::L2Squared);
        let filter = filter_or_expr(
            filter_range_expr("price", leaph_gql::ast::CmpOp::Lt, Value::Int64(10)),
            filter_range_expr("price", leaph_gql::ast::CmpOp::Ge, Value::Int64(50)),
        );
        let mut plan = non_leading_search_plan_with_distance();
        // Remove the leading Author label proof by clearing it.
        if let PlanOp::NodeScan { label, .. } = &mut plan.ops_mut()[0] {
            *label = None;
        }
        if let PlanOp::Search { provider, .. } = &mut plan.ops_mut()[1] {
            let SearchProviderPlan::VectorIndex { filter: f, .. } = provider;
            *f = Some(filter);
        }

        let err = analyze_search_shape(&plan, graph_id, &store)
            .expect_err("non-leading range disjunction without label proof must fail");
        assert!(
            err.to_string()
                .contains("requires a statically proved label"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn try_execute_gql_search_rejects_dispatch_blocked() {
        let (store, _admin, graph_id) = catalog_test_support::setup();
        register_vector_index_for_test(&store, graph_id, VectorMetric::L2Squared);
        // Restore the production fail-closed stored state so the dynamic gate is exercised.
        vector_index_catalog::set_vector_index_activation_state_for_test(
            graph_id,
            1,
            vector_index_catalog::VectorIndexActivationState::DispatchBlocked,
        )
        .unwrap();
        let plan = search_plan_with_output(SearchOutputKind::Distance, "distance");
        let result = pollster::block_on(try_execute_gql_search(
            SearchEntry {
                plan: &plan,
                graph_id,
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &RouterGraphStats::from_catalog(
                    graph_id,
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                ),
                store: &store,
                caller: Principal::anonymous(),
            },
            vector_search_unreachable(),
        ));
        let err = result.expect_err("DispatchBlocked must fail");
        assert!(
            err.to_string()
                .contains("vector dispatch activation blocked"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn try_execute_gql_search_filtered_gate_checked_before_candidate_lookup() {
        let (store, admin, graph_id) = catalog_test_support::setup_with_shard(ShardId::new(0));
        register_vector_index_for_test(&store, graph_id, VectorMetric::L2Squared);
        // setup_with_shard creates the tenant.main graph with one shard; intern the Document label
        // and category property, plus the exact index, so the only remaining failure path is the
        // dispatch gate.
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern label");
        catalog_test_support::intern_property(
            &store,
            admin,
            catalog_test_support::GRAPH,
            "category",
        );
        futures::executor::block_on(crate::index_catalog::create_test_property_index(
            graph_id,
            crate::index_ddl::IndexTarget {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "category".into(),
                edge_direction: None,
            },
        ))
        .expect("create exact index");
        // Force the activation state back to DispatchBlocked. The target is set, so this is the
        // production fail-closed state; the gate must fire before the candidate lookup.
        vector_index_catalog::set_vector_index_activation_state_for_test(
            graph_id,
            1,
            vector_index_catalog::VectorIndexActivationState::DispatchBlocked,
        )
        .unwrap();
        let plan = search_plan_with_filter(filter_eq_expr("category", Value::Text("doc".into())));
        let result = pollster::block_on(try_execute_gql_search(
            SearchEntry {
                plan: &plan,
                graph_id,
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &RouterGraphStats::from_catalog(
                    graph_id,
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                ),
                store: &store,
                caller: Principal::anonymous(),
            },
            vector_search_unreachable(),
        ));
        let err = result.expect_err("DispatchBlocked must fail even with empty candidates");
        assert!(
            err.to_string()
                .contains("vector dispatch activation blocked"),
            "expected activation blocked, got {err}"
        );
    }

    #[test]
    fn try_execute_gql_search_filtered_rejects_missing_exact_index() {
        let (store, admin, graph_id) = catalog_test_support::setup();
        register_vector_index_for_test(&store, graph_id, VectorMetric::L2Squared);
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern label");
        catalog_test_support::intern_property(
            &store,
            admin,
            catalog_test_support::GRAPH,
            "category",
        );
        // Property "category" is registered, but there is no active vertex equality index for
        // (Document, category).
        let plan = search_plan_with_filter(filter_eq_expr("category", Value::Text("doc".into())));
        let result = pollster::block_on(try_execute_gql_search(
            SearchEntry {
                plan: &plan,
                graph_id,
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &RouterGraphStats::from_catalog(
                    graph_id,
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                ),
                store: &store,
                caller: Principal::anonymous(),
            },
            vector_search_unreachable(),
        ));
        let err = result.expect_err("missing property must fail");
        assert!(
            err.to_string()
                .contains("requires one active vertex property index"),
            "unexpected error: {err}"
        );
    }

    // --- ADR 0034: non-leading filtered SEARCH label-proof tests ---

    fn is_labeled_expr(var: &str, label: &str, negated: bool) -> Expr {
        Expr::new(ExprKind::IsLabeled {
            expr: Box::new(Expr::new(ExprKind::Variable(var.to_string()))),
            label: leaph_gql::types::LabelExpr::Name(label.to_string()),
            negated,
        })
    }

    fn non_leading_search_plan_with_property_filter_proof(filter: Expr) -> PhysicalPlan {
        PhysicalPlan::from_ops(vec![
            PlanOp::NodeScan {
                variable: "a".into(),
                label: Some("Author".into()),
                property_projection: None,
            },
            PlanOp::Expand {
                ordered_by: None,
                src: "a".into(),
                edge: "e".into(),
                dst: "d".into(),
                direction: leaph_gql::types::EdgeDirection::PointingRight,
                label: Some("WROTE".into()),
                label_expr: None,
                var_len: None,
                indexed_edge_equality: None,
                edge_inline_property_predicate: None,
                edge_inline_vector_predicate: None,
                edge_property_projection: None,
                dst_property_projection: None,
                hop_aux_binding: None,
                emit_edge_binding: true,
                near_group_var: None,
                far_group_var: None,
                path_var: None,
                emit_path_binding: true,
            },
            PlanOp::PropertyFilter {
                predicates: vec![is_labeled_expr("d", "Document", false)],
                stage: 0,
            },
            PlanOp::Search {
                binding: "d".into(),
                provider: SearchProviderPlan::VectorIndex {
                    text: None,
                    index_name: vec!["doc_vec".into()],
                    query: bytes_expr(vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]),
                    limit: Expr::int(10),
                    filter: Some(filter),
                    expand: None,
                    rerank: None,
                },
                output: SearchOutputPlan {
                    kind: SearchOutputKind::Distance,
                    alias: "distance".into(),
                },
            },
            PlanOp::Project {
                columns: vec![],
                distinct: false,
            },
        ])
    }

    fn non_leading_search_plan_with_node_scan_label_proof(filter: Expr) -> PhysicalPlan {
        PhysicalPlan::from_ops(vec![
            PlanOp::NodeScan {
                variable: "a".into(),
                label: Some("Author".into()),
                property_projection: None,
            },
            PlanOp::NodeScan {
                variable: "d".into(),
                label: Some("Document".into()),
                property_projection: None,
            },
            PlanOp::Search {
                binding: "d".into(),
                provider: SearchProviderPlan::VectorIndex {
                    text: None,
                    index_name: vec!["doc_vec".into()],
                    query: bytes_expr(vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]),
                    limit: Expr::int(10),
                    filter: Some(filter),
                    expand: None,
                    rerank: None,
                },
                output: SearchOutputPlan {
                    kind: SearchOutputKind::Distance,
                    alias: "distance".into(),
                },
            },
            PlanOp::Project {
                columns: vec![],
                distinct: false,
            },
        ])
    }

    #[test]
    fn analyze_search_shape_accepts_non_leading_filtered_property_filter_proof() {
        let (store, admin, graph_id) = catalog_test_support::setup();
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern Document");
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Author")
            .expect("intern Author");
        let plan = non_leading_search_plan_with_property_filter_proof(filter_eq_expr(
            "category",
            Value::Text("doc".into()),
        ));
        let position = analyze_search_shape(&plan, graph_id, &store)
            .expect("non-leading filtered shape with property-filter proof");
        assert!(matches!(position, SearchPosition::NonLeading(_)));
    }

    #[test]
    fn analyze_search_shape_accepts_non_leading_filtered_node_scan_proof() {
        let (store, admin, graph_id) = catalog_test_support::setup();
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern Document");
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Author")
            .expect("intern Author");
        let plan = non_leading_search_plan_with_node_scan_label_proof(filter_eq_expr(
            "category",
            Value::Text("doc".into()),
        ));
        let position = analyze_search_shape(&plan, graph_id, &store)
            .expect("non-leading filtered shape with node-scan proof");
        assert!(matches!(position, SearchPosition::NonLeading(_)));
    }

    #[test]
    fn analyze_search_shape_accepts_repeated_same_label_proof() {
        let (store, admin, graph_id) = catalog_test_support::setup();
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern Document");
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Author")
            .expect("intern Author");
        let mut plan = non_leading_search_plan_with_node_scan_label_proof(filter_eq_expr(
            "category",
            Value::Text("doc".into()),
        ));
        // Add a redundant PropertyFilter IsLabeled(d, Document) before Search.
        plan.ops_mut().insert(
            2,
            PlanOp::PropertyFilter {
                predicates: vec![is_labeled_expr("d", "Document", false)],
                stage: 0,
            },
        );
        let position = analyze_search_shape(&plan, graph_id, &store)
            .expect("repeated same-label proof should be accepted");
        assert!(matches!(position, SearchPosition::NonLeading(_)));
    }

    #[test]
    fn analyze_search_shape_rejects_non_leading_filtered_missing_label() {
        let (store, _admin, graph_id) = catalog_test_support::setup();
        let mut plan = non_leading_search_plan_with_distance();
        if let PlanOp::Search { provider, .. } = &mut plan.ops_mut()[1] {
            let SearchProviderPlan::VectorIndex { filter, .. } = provider;
            *filter = Some(filter_eq_expr("category", Value::Text("doc".into())));
        }
        let err = analyze_search_shape(&plan, graph_id, &store)
            .expect_err("non-leading filtered search without label proof");
        assert!(
            err.to_string()
                .contains("requires a statically proved label"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn analyze_search_shape_rejects_non_leading_filtered_two_labels() {
        let (store, admin, graph_id) = catalog_test_support::setup();
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern Document");
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Other")
            .expect("intern Other");
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Author")
            .expect("intern Author");
        let mut plan = non_leading_search_plan_with_node_scan_label_proof(filter_eq_expr(
            "category",
            Value::Text("doc".into()),
        ));
        // Add a contradictory PropertyFilter IsLabeled(d, Other) before Search.
        plan.ops_mut().insert(
            2,
            PlanOp::PropertyFilter {
                predicates: vec![is_labeled_expr("d", "Other", false)],
                stage: 0,
            },
        );
        let err =
            analyze_search_shape(&plan, graph_id, &store).expect_err("two distinct label proofs");
        assert!(
            err.to_string().contains("multiple distinct labels"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn analyze_search_shape_rejects_non_leading_filtered_negated_label() {
        let (store, _admin, graph_id) = catalog_test_support::setup();
        let mut plan = non_leading_search_plan_with_distance();
        plan.ops_mut().insert(
            1,
            PlanOp::PropertyFilter {
                predicates: vec![is_labeled_expr("d", "Document", true)],
                stage: 0,
            },
        );
        if let PlanOp::Search { provider, .. } = &mut plan.ops_mut()[2] {
            let SearchProviderPlan::VectorIndex { filter, .. } = provider;
            *filter = Some(filter_eq_expr("category", Value::Text("doc".into())));
        }
        let err = analyze_search_shape(&plan, graph_id, &store).expect_err("negated label proof");
        assert!(
            err.to_string().contains("must not be negated"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn analyze_search_shape_rejects_non_leading_filtered_label_after_search() {
        let (store, admin, graph_id) = catalog_test_support::setup();
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern Document");
        let mut plan = non_leading_search_plan_with_distance();
        if let PlanOp::Search { provider, .. } = &mut plan.ops_mut()[1] {
            let SearchProviderPlan::VectorIndex { filter, .. } = provider;
            *filter = Some(filter_eq_expr("category", Value::Text("doc".into())));
        }
        // Append the label proof after SEARCH so it is not in the prefix.
        plan.ops_mut().insert(
            2,
            PlanOp::PropertyFilter {
                predicates: vec![is_labeled_expr("d", "Document", false)],
                stage: 0,
            },
        );
        let err =
            analyze_search_shape(&plan, graph_id, &store).expect_err("label proof after search");
        assert!(
            err.to_string()
                .contains("requires a statically proved label"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn analyze_search_shape_rejects_non_leading_filtered_rebound_variable() {
        let (store, admin, graph_id) = catalog_test_support::setup();
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern Document");
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Author")
            .expect("intern Author");
        let mut plan = non_leading_search_plan_with_node_scan_label_proof(filter_eq_expr(
            "category",
            Value::Text("doc".into()),
        ));
        // Insert a Let that rebinds d between the proof and the Search.
        plan.ops_mut().insert(
            2,
            PlanOp::Let {
                bindings: vec![leaph_gql::ast::LetBinding {
                    span: leaph_gql::token::Span::DUMMY,
                    variable: "d".to_string(),
                    value: Expr::new(ExprKind::Variable("a".to_string())),
                }],
            },
        );
        let err =
            analyze_search_shape(&plan, graph_id, &store).expect_err("rebound searched variable");
        assert!(
            err.to_string()
                .contains("invalidated by a later prefix operator"),
            "unexpected error: {err}"
        );
    }
    #[test]
    fn analyze_search_shape_accepts_non_leading_filtered_search_with_src_expand() {
        let (store, admin, graph_id) = catalog_test_support::setup();
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern Document");
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Author")
            .expect("intern Author");
        // d is introduced by a NodeScan proof, then used as the src of a later Expand.
        // Reading d as an expand source must not invalidate the earlier label proof.
        let mut plan = non_leading_search_plan_with_node_scan_label_proof(filter_eq_expr(
            "category",
            Value::Text("doc".into()),
        ));
        plan.ops_mut().insert(
            2,
            PlanOp::Expand {
                ordered_by: None,
                src: "d".into(),
                edge: "e".into(),
                dst: "x".into(),
                direction: leaph_gql::types::EdgeDirection::PointingRight,
                label: Some("CITES".into()),
                label_expr: None,
                var_len: None,
                indexed_edge_equality: None,
                edge_inline_property_predicate: None,
                edge_inline_vector_predicate: None,
                edge_property_projection: None,
                dst_property_projection: None,
                hop_aux_binding: None,
                emit_edge_binding: true,
                near_group_var: None,
                far_group_var: None,
                path_var: None,
                emit_path_binding: true,
            },
        );
        let position = analyze_search_shape(&plan, graph_id, &store)
            .expect("expand source read should not invalidate label proof");
        assert!(matches!(position, SearchPosition::NonLeading(_)));
    }

    #[test]
    fn try_execute_gql_search_non_leading_filtered_rejects_missing_exact_index() {
        let (store, admin, graph_id) = catalog_test_support::setup();
        register_vector_index_for_test(&store, graph_id, VectorMetric::L2Squared);
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern label");
        catalog_test_support::intern_property(
            &store,
            admin,
            catalog_test_support::GRAPH,
            "category",
        );
        // Property "category" is registered but there is no active vertex equality index for
        // (Document, category).
        let plan = non_leading_search_plan_with_property_filter_proof(filter_eq_expr(
            "category",
            Value::Text("doc".into()),
        ));
        let result = pollster::block_on(try_execute_gql_search(
            SearchEntry {
                plan: &plan,
                graph_id,
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &RouterGraphStats::from_catalog(
                    graph_id,
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                ),
                store: &store,
                caller: Principal::anonymous(),
            },
            vector_search_unreachable(),
        ));
        let err = result.expect_err("missing exact index must fail");
        assert!(
            err.to_string()
                .contains("requires one active vertex property index"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn try_execute_gql_search_non_leading_filtered_gate_checked_before_candidate_lookup() {
        let (store, admin, graph_id) = catalog_test_support::setup_with_shard(ShardId::new(0));
        register_vector_index_for_test(&store, graph_id, VectorMetric::L2Squared);
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern label");
        catalog_test_support::intern_property(
            &store,
            admin,
            catalog_test_support::GRAPH,
            "category",
        );
        futures::executor::block_on(crate::index_catalog::create_test_property_index(
            graph_id,
            crate::index_ddl::IndexTarget {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "category".into(),
                edge_direction: None,
            },
        ))
        .expect("create exact index");
        vector_index_catalog::set_vector_index_activation_state_for_test(
            graph_id,
            1,
            vector_index_catalog::VectorIndexActivationState::DispatchBlocked,
        )
        .unwrap();
        let plan = non_leading_search_plan_with_property_filter_proof(filter_eq_expr(
            "category",
            Value::Text("doc".into()),
        ));
        let result = pollster::block_on(try_execute_gql_search(
            SearchEntry {
                plan: &plan,
                graph_id,
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &RouterGraphStats::from_catalog(
                    graph_id,
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                ),
                store: &store,
                caller: Principal::anonymous(),
            },
            vector_search_unreachable(),
        ));
        let err = result.expect_err("DispatchBlocked must fail even with empty candidates");
        assert!(
            err.to_string()
                .contains("vector dispatch activation blocked"),
            "expected activation blocked, got {err}"
        );
    }

    #[test]
    fn extract_search_filter_accepts_eight_arm_conjunction() {
        let mut arms: Vec<Expr> = (1..=8)
            .map(|i| filter_eq_expr(format!("p{i}").as_str(), Value::Int64(i)))
            .collect();
        // Build a left-deep AND tree; order is preserved for client-side extraction.
        let mut filter = arms.remove(0);
        for arm in arms {
            filter = filter_and_expr(filter, arm);
        }
        let f = extract_search_filter("d", &filter).expect("eight equality arms");
        let extracted = match f {
            SearchFilter::Equality(arms) => arms,
            _ => panic!("expected equality filter"),
        };
        assert_eq!(extracted.len(), 8);
        let props: Vec<_> = extracted.iter().map(|a| a.property_name.as_str()).collect();
        assert!(props.contains(&"p1"));
        assert!(props.contains(&"p8"));
    }

    #[test]
    fn extract_search_filter_accepts_nine_arm_conjunction() {
        let mut arms: Vec<Expr> = (1..=9)
            .map(|i| filter_eq_expr(format!("p{i}").as_str(), Value::Int64(i)))
            .collect();
        let mut filter = arms.remove(0);
        for arm in arms {
            filter = filter_and_expr(filter, arm);
        }
        let f = extract_search_filter("d", &filter).expect("nine equality arms");
        let extracted = match f {
            SearchFilter::Equality(arms) => arms,
            _ => panic!("expected equality filter"),
        };
        assert_eq!(extracted.len(), 9);
    }

    #[test]
    fn extract_search_filter_accepts_sixteen_arm_conjunction() {
        let mut arms: Vec<Expr> = (1..=16)
            .map(|i| filter_eq_expr(format!("p{i}").as_str(), Value::Int64(i)))
            .collect();
        let mut filter = arms.remove(0);
        for arm in arms {
            filter = filter_and_expr(filter, arm);
        }
        let f = extract_search_filter("d", &filter).expect("sixteen equality arms");
        let extracted = match f {
            SearchFilter::Equality(arms) => arms,
            _ => panic!("expected equality filter"),
        };
        assert_eq!(extracted.len(), 16);
    }

    #[test]
    fn extract_search_filter_rejects_seventeen_arm_conjunction() {
        let mut arms: Vec<Expr> = (1..=17)
            .map(|i| filter_eq_expr(format!("p{i}").as_str(), Value::Int64(i)))
            .collect();
        let mut filter = arms.remove(0);
        for arm in arms {
            filter = filter_and_expr(filter, arm);
        }
        let err = extract_search_filter("d", &filter).expect_err("seventeen arms must fail");
        assert!(
            err.to_string().contains("at most 16 equality conjuncts"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn extract_search_filter_rejects_duplicate_property_in_eight_arm_conjunction() {
        let arms: Vec<Expr> = (1..=7)
            .map(|i| filter_eq_expr(format!("p{i}").as_str(), Value::Int64(i)))
            .chain(std::iter::once(filter_eq_expr("p3", Value::Int64(99))))
            .collect();
        let mut filter = arms[0].clone();
        for arm in &arms[1..] {
            filter = filter_and_expr(filter, arm.clone());
        }
        let err = extract_search_filter("d", &filter).expect_err("duplicate property must fail");
        assert!(
            err.to_string().contains("distinct properties"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn extract_search_filter_accepts_two_arm_conjunction() {
        let left = filter_eq_expr("category", Value::Text("doc".into()));
        let right = filter_eq_expr("tenant_id", Value::Int64(7));
        let f = extract_search_filter("d", &filter_and_expr(left, right)).expect("two arms");
        let arms = match f {
            SearchFilter::Equality(arms) => arms,
            _ => panic!("expected equality filter"),
        };
        assert_eq!(arms.len(), 2);
        let props: Vec<_> = arms.iter().map(|a| a.property_name.as_str()).collect();
        assert!(props.contains(&"category"));
        assert!(props.contains(&"tenant_id"));
    }

    #[test]
    fn extract_search_filter_rejects_duplicate_property_in_conjunction() {
        let left = filter_eq_expr("category", Value::Text("doc".into()));
        let right = filter_eq_expr("category", Value::Int64(7));
        let err = extract_search_filter("d", &filter_and_expr(left, right))
            .expect_err("duplicate property must fail");
        assert!(
            err.to_string().contains("distinct properties"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn try_execute_gql_search_non_leading_conjunction_rejects_missing_second_exact_index() {
        let (store, admin, graph_id) = catalog_test_support::setup();
        register_vector_index_for_test(&store, graph_id, VectorMetric::L2Squared);
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern label");
        catalog_test_support::intern_property(
            &store,
            admin,
            catalog_test_support::GRAPH,
            "category",
        );
        catalog_test_support::intern_property(
            &store,
            admin,
            catalog_test_support::GRAPH,
            "tenant_id",
        );
        // Only category has an active vertex equality index; tenant_id is covered but no index.
        futures::executor::block_on(crate::index_catalog::create_test_property_index(
            graph_id,
            crate::index_ddl::IndexTarget {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "category".into(),
                edge_direction: None,
            },
        ))
        .expect("create category index");
        let filter = filter_and_expr(
            filter_eq_expr("category", Value::Text("doc".into())),
            filter_eq_expr("tenant_id", Value::Int64(7)),
        );
        let plan = non_leading_search_plan_with_property_filter_proof(filter);
        let result = pollster::block_on(try_execute_gql_search(
            SearchEntry {
                plan: &plan,
                graph_id,
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &RouterGraphStats::from_catalog(
                    graph_id,
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                ),
                store: &store,
                caller: Principal::anonymous(),
            },
            vector_search_unreachable(),
        ));
        let err = result.expect_err("missing second exact index must fail");
        assert!(
            err.to_string()
                .contains("requires one active vertex property index"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn extract_search_filter_accepts_numeric_range_operators() {
        for op in [
            leaph_gql::ast::CmpOp::Ge,
            leaph_gql::ast::CmpOp::Gt,
            leaph_gql::ast::CmpOp::Le,
            leaph_gql::ast::CmpOp::Lt,
        ] {
            let f = extract_search_filter("d", &filter_range_expr("price", op, Value::Int64(5)))
                .expect("range predicate must be accepted");
            match f {
                SearchFilter::Range(ranges) => {
                    assert_eq!(ranges.len(), 1);
                    assert_eq!(ranges[0].property_name, "price");
                    assert_eq!(ranges[0].op, op);
                }
                _ => panic!("expected range filter for {op:?}"),
            }
        }
    }

    #[test]
    fn extract_search_filter_normalizes_reversed_range_operands() {
        let filter = Expr::new(ExprKind::Compare {
            left: Box::new(Expr::new(ExprKind::Literal(Value::Int64(5)))),
            op: leaph_gql::ast::CmpOp::Lt,
            right: Box::new(Expr::new(ExprKind::PropertyAccess {
                expr: Box::new(Expr::new(ExprKind::Variable("d".to_string()))),
                property: "price".to_string(),
            })),
        });
        let f = extract_search_filter("d", &filter).expect("reversed range operands");
        match f {
            SearchFilter::Range(ranges) => {
                assert_eq!(ranges.len(), 1);
                assert_eq!(ranges[0].property_name, "price");
                // 5 < d.price normalizes to d.price > 5.
                assert_eq!(ranges[0].op, leaph_gql::ast::CmpOp::Gt);
            }
            _ => panic!("expected range filter"),
        }
    }

    #[test]
    fn extract_search_filter_accepts_two_sided_range() {
        let lower = filter_range_expr("price", leaph_gql::ast::CmpOp::Ge, Value::Int64(5));
        let upper = filter_range_expr("price", leaph_gql::ast::CmpOp::Lt, Value::Int64(10));
        let f = extract_search_filter("d", &filter_and_expr(lower, upper))
            .expect("two-sided range must be accepted");
        match f {
            SearchFilter::Range(ranges) => {
                assert_eq!(ranges.len(), 2);
                assert!(ranges.iter().all(|r| r.property_name == "price"));
            }
            _ => panic!("expected range filter"),
        }
    }

    #[test]
    fn extract_search_filter_accepts_two_sided_range_reversed_order() {
        let upper = filter_range_expr("price", leaph_gql::ast::CmpOp::Lt, Value::Int64(10));
        let lower = filter_range_expr("price", leaph_gql::ast::CmpOp::Ge, Value::Int64(5));
        let f = extract_search_filter("d", &filter_and_expr(upper, lower))
            .expect("two-sided range in any order must be accepted");
        match f {
            SearchFilter::Range(ranges) => assert_eq!(ranges.len(), 2),
            _ => panic!("expected range filter"),
        }
    }

    #[test]
    fn extract_search_filter_rejects_two_lower_bounds() {
        let a = filter_range_expr("price", leaph_gql::ast::CmpOp::Ge, Value::Int64(5));
        let b = filter_range_expr("price", leaph_gql::ast::CmpOp::Gt, Value::Int64(2));
        let err = extract_search_filter("d", &filter_and_expr(a, b))
            .expect_err("two lower bounds must fail");
        assert!(
            err.to_string().contains("lower bound"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn extract_search_filter_rejects_two_upper_bounds() {
        let a = filter_range_expr("price", leaph_gql::ast::CmpOp::Lt, Value::Int64(10));
        let b = filter_range_expr("price", leaph_gql::ast::CmpOp::Le, Value::Int64(8));
        let err = extract_search_filter("d", &filter_and_expr(a, b))
            .expect_err("two upper bounds must fail");
        assert!(
            err.to_string().contains("upper bound"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn extract_search_filter_rejects_two_sided_range_different_properties() {
        let lower = filter_range_expr("price", leaph_gql::ast::CmpOp::Ge, Value::Int64(5));
        let upper = filter_range_expr("score", leaph_gql::ast::CmpOp::Lt, Value::Int64(10));
        let err = extract_search_filter("d", &filter_and_expr(lower, upper))
            .expect_err("different-property two-sided range must fail");
        assert!(
            err.to_string().contains("same property"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn extract_search_filter_accepts_mixed_equality_and_range_distinct_properties() {
        let eq = filter_eq_expr("category", Value::Text("doc".into()));
        let range = filter_range_expr("price", leaph_gql::ast::CmpOp::Ge, Value::Int64(5));
        let f = extract_search_filter("d", &filter_and_expr(eq, range))
            .expect("mixed equality/range on distinct properties must be accepted");
        match f {
            SearchFilter::Mixed(arms, ranges) => {
                assert_eq!(arms.len(), 1);
                assert_eq!(arms[0].property_name, "category");
                assert_eq!(ranges.len(), 1);
                assert_eq!(ranges[0].property_name, "price");
                assert_eq!(ranges[0].op, leaph_gql::ast::CmpOp::Ge);
            }
            _ => panic!("expected Mixed filter"),
        }
    }

    #[test]
    fn extract_search_filter_accepts_mixed_equality_plus_two_sided_range() {
        let eq = filter_eq_expr("category", Value::Text("doc".into()));
        let lower = filter_range_expr("price", leaph_gql::ast::CmpOp::Ge, Value::Int64(5));
        let upper = filter_range_expr("price", leaph_gql::ast::CmpOp::Lt, Value::Int64(10));
        let inner = filter_and_expr(lower, upper);
        let f = extract_search_filter("d", &filter_and_expr(eq, inner))
            .expect("mixed equality plus two-sided range must be accepted");
        match f {
            SearchFilter::Mixed(arms, ranges) => {
                assert_eq!(arms.len(), 1);
                assert_eq!(arms[0].property_name, "category");
                assert_eq!(ranges.len(), 2);
                assert!(ranges.iter().all(|r| r.property_name == "price"));
            }
            _ => panic!("expected Mixed filter"),
        }
    }

    #[test]
    fn extract_search_filter_accepts_mixed_equality_plus_two_sided_range_reversed_order() {
        let eq = filter_eq_expr("category", Value::Text("doc".into()));
        let lower = filter_range_expr("price", leaph_gql::ast::CmpOp::Ge, Value::Int64(5));
        let upper = filter_range_expr("price", leaph_gql::ast::CmpOp::Lt, Value::Int64(10));
        // Equality between the two range arms.
        let f = extract_search_filter("d", &filter_and_expr(filter_and_expr(lower, eq), upper))
            .expect("equality in the middle must be accepted");
        assert!(
            matches!(f, SearchFilter::Mixed(..)),
            "expected Mixed filter"
        );
    }

    #[test]
    fn extract_search_filter_accepts_mixed_two_equalities_plus_range() {
        let a = filter_eq_expr("category", Value::Text("doc".into()));
        let b = filter_eq_expr("tenant", Value::Int64(7));
        let range = filter_range_expr("price", leaph_gql::ast::CmpOp::Ge, Value::Int64(5));
        let inner = filter_and_expr(a, range);
        let f = extract_search_filter("d", &filter_and_expr(b, inner))
            .expect("two equalities plus range must be accepted");
        assert!(
            matches!(f, SearchFilter::Mixed(ref arms, ref ranges) if arms.len() == 2 && ranges.len() == 1),
            "expected Mixed with two equality arms and one range: {f:?}"
        );
    }

    #[test]
    fn extract_search_filter_rejects_mixed_equality_plus_two_sided_range_same_property() {
        let eq = filter_eq_expr("price", Value::Int64(5));
        let lower = filter_range_expr("price", leaph_gql::ast::CmpOp::Ge, Value::Int64(5));
        let upper = filter_range_expr("price", leaph_gql::ast::CmpOp::Lt, Value::Int64(10));
        let inner = filter_and_expr(lower, upper);
        let err = extract_search_filter("d", &filter_and_expr(eq, inner))
            .expect_err("same-property equality plus two-sided range must fail");
        assert!(
            err.to_string().contains("distinct properties"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn extract_search_filter_accepts_mixed_equality_and_range_reversed_conjunct_order() {
        let eq = filter_eq_expr("category", Value::Text("doc".into()));
        let range = filter_range_expr("price", leaph_gql::ast::CmpOp::Ge, Value::Int64(5));
        let f = extract_search_filter("d", &filter_and_expr(range, eq))
            .expect("range-then-equality order must be accepted");
        assert!(
            matches!(f, SearchFilter::Mixed(..)),
            "expected Mixed filter"
        );
    }

    #[test]
    fn extract_search_filter_rejects_mixed_equality_and_range_same_property() {
        let eq = filter_eq_expr("price", Value::Int64(50));
        let range = filter_range_expr("price", leaph_gql::ast::CmpOp::Ge, Value::Int64(5));
        let err = extract_search_filter("d", &filter_and_expr(eq, range))
            .expect_err("same-property mixed equality/range must fail");
        assert!(
            err.to_string().contains("distinct properties"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn extract_search_filter_accepts_mixed_nine_equality_arms_plus_range() {
        let mut conjunction =
            filter_range_expr("price", leaph_gql::ast::CmpOp::Ge, Value::Int64(0));
        for i in 0..9 {
            let arm = filter_eq_expr(&format!("prop_{i}"), Value::Text(format!("v{i}")));
            conjunction = filter_and_expr(conjunction, arm);
        }
        let f = extract_search_filter("d", &conjunction)
            .expect("nine equality arms plus range must be accepted");
        assert!(matches!(f, SearchFilter::Mixed { .. }));
    }

    #[test]
    fn resolve_filtered_range_candidates_short_circuits_empty_intersection() {
        let (store, admin, graph_id) = catalog_test_support::setup_with_shard(ShardId::new(0));
        let label_id = store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern label");
        catalog_test_support::intern_property(&store, admin, catalog_test_support::GRAPH, "price");
        futures::executor::block_on(crate::index_catalog::create_test_property_index(
            graph_id,
            crate::index_ddl::IndexTarget {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "price".into(),
                edge_direction: None,
            },
        ))
        .expect("create price index");

        // d.price > 10 AND d.price <= 10: the intersection is empty. The Router must short-circuit
        // before issuing a Property Index request and return an empty candidate vector.
        let filter = SearchFilter::Range(vec![
            SearchFilterRange {
                property_name: "price".into(),
                op: leaph_gql::ast::CmpOp::Gt,
                value_expr: Expr::new(ExprKind::Literal(Value::Int64(10))),
            },
            SearchFilterRange {
                property_name: "price".into(),
                op: leaph_gql::ast::CmpOp::Le,
                value_expr: Expr::new(ExprKind::Literal(Value::Int64(10))),
            },
        ]);
        let params = BTreeMap::new();
        let candidates = pollster::block_on(resolve_filtered_candidates(
            graph_id, &store, label_id, "d", &filter, &params,
        ))
        .expect("resolve filtered candidates");
        assert!(
            candidates.is_empty(),
            "empty intersection must yield no candidates"
        );
    }

    #[test]
    fn resolve_filtered_range_interval_intersects_mixed_numeric_widths() {
        let (store, admin, graph_id) = catalog_test_support::setup_with_shard(ShardId::new(0));
        let label_id = store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern label");
        catalog_test_support::intern_property(&store, admin, catalog_test_support::GRAPH, "price");
        futures::executor::block_on(crate::index_catalog::create_test_property_index(
            graph_id,
            crate::index_ddl::IndexTarget {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "price".into(),
                edge_direction: None,
            },
        ))
        .expect("create price index");

        // d.price >= 5 (Int64) AND d.price < 10.0 (Float64) must produce a non-empty encoded
        // interval, proving mixed-width values share the same canonical numeric domain.
        let ranges = vec![
            SearchFilterRange {
                property_name: "price".into(),
                op: leaph_gql::ast::CmpOp::Ge,
                value_expr: Expr::new(ExprKind::Literal(Value::Int64(5))),
            },
            SearchFilterRange {
                property_name: "price".into(),
                op: leaph_gql::ast::CmpOp::Lt,
                value_expr: Expr::new(ExprKind::Literal(Value::Float64(10.0))),
            },
        ];
        let params = BTreeMap::new();
        let interval =
            resolve_filtered_range_interval(graph_id, &store, label_id, "d", &ranges, &params)
                .expect("resolve interval");
        let (_property_id, _physical_index_id, low, high) =
            interval.expect("interval must be non-empty");
        assert!(
            low < high,
            "mixed-width intersection must produce a valid half-open interval"
        );
    }

    #[test]
    fn resolve_filtered_range_interval_accepts_text_domain_clamped() {
        let (store, admin, graph_id) = catalog_test_support::setup_with_shard(ShardId::new(0));
        let label_id = store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .unwrap();
        catalog_test_support::intern_property(
            &store,
            admin,
            catalog_test_support::GRAPH,
            "category",
        );
        futures::executor::block_on(crate::index_catalog::create_test_property_index(
            graph_id,
            crate::index_ddl::IndexTarget {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "category".into(),
                edge_direction: None,
            },
        ))
        .expect("create exact index");

        // Text range literals are now accepted and clamp to the TEXT comparison domain.
        let ranges = vec![SearchFilterRange {
            property_name: "category".into(),
            op: leaph_gql::ast::CmpOp::Ge,
            value_expr: Expr::new(ExprKind::Literal(Value::Text("doc".into()))),
        }];
        let params = BTreeMap::new();
        let interval =
            resolve_filtered_range_interval(graph_id, &store, label_id, "d", &ranges, &params)
                .expect("text range resolves");
        let (_property_id, _physical_index_id, low, high) =
            interval.expect("interval must be non-empty");
        assert_eq!(
            low,
            value_to_index_key_bytes(&Value::Text("doc".into()))
                .unwrap()
                .unwrap()
        );
        // TEXT domain ceiling (tag 6 + 1): postings from other domains can never leak in.
        assert_eq!(high, vec![7]);
    }

    #[test]
    fn try_execute_gql_search_mixed_rejects_missing_range_index() {
        let (store, admin, graph_id) = catalog_test_support::setup();
        register_vector_index_for_test(&store, graph_id, VectorMetric::L2Squared);
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern label");
        catalog_test_support::intern_property(
            &store,
            admin,
            catalog_test_support::GRAPH,
            "category",
        );
        catalog_test_support::intern_property(&store, admin, catalog_test_support::GRAPH, "price");
        // Only the equality index exists; the range index is missing.
        futures::executor::block_on(crate::index_catalog::create_test_property_index(
            graph_id,
            crate::index_ddl::IndexTarget {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "category".into(),
                edge_direction: None,
            },
        ))
        .expect("create category index");

        let filter = filter_mixed_expr(
            "category",
            Value::Text("doc".into()),
            "price",
            leaph_gql::ast::CmpOp::Ge,
            Value::Int64(5),
        );
        let plan = search_plan_with_filter(filter);
        let result = pollster::block_on(try_execute_gql_search(
            SearchEntry {
                plan: &plan,
                graph_id,
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &RouterGraphStats::from_catalog(
                    graph_id,
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                ),
                store: &store,
                caller: Principal::anonymous(),
            },
            vector_search_unreachable(),
        ));
        let err = result.expect_err("missing range index must fail");
        assert!(
            err.to_string()
                .contains("requires one active vertex property index"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn try_execute_gql_search_mixed_rejects_missing_equality_index() {
        let (store, admin, graph_id) = catalog_test_support::setup();
        register_vector_index_for_test(&store, graph_id, VectorMetric::L2Squared);
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern label");
        catalog_test_support::intern_property(
            &store,
            admin,
            catalog_test_support::GRAPH,
            "category",
        );
        catalog_test_support::intern_property(&store, admin, catalog_test_support::GRAPH, "price");
        // Only the range index exists; the equality index is missing.
        futures::executor::block_on(crate::index_catalog::create_test_property_index(
            graph_id,
            crate::index_ddl::IndexTarget {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "price".into(),
                edge_direction: None,
            },
        ))
        .expect("create price index");

        let filter = filter_mixed_expr(
            "category",
            Value::Text("doc".into()),
            "price",
            leaph_gql::ast::CmpOp::Ge,
            Value::Int64(5),
        );
        let plan = search_plan_with_filter(filter);
        let result = pollster::block_on(try_execute_gql_search(
            SearchEntry {
                plan: &plan,
                graph_id,
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &RouterGraphStats::from_catalog(
                    graph_id,
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                ),
                store: &store,
                caller: Principal::anonymous(),
            },
            vector_search_unreachable(),
        ));
        let err = result.expect_err("missing equality index must fail");
        assert!(
            err.to_string()
                .contains("requires one active vertex property index"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn resolve_filtered_range_interval_pins_datetime_subtype() {
        let (store, admin, graph_id) = catalog_test_support::setup_with_shard(ShardId::new(0));
        let label_id = store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .unwrap();
        catalog_test_support::intern_property(&store, admin, catalog_test_support::GRAPH, "price");
        futures::executor::block_on(crate::index_catalog::create_test_property_index(
            graph_id,
            crate::index_ddl::IndexTarget {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "price".into(),
                edge_direction: None,
            },
        ))
        .expect("create price index");

        // DateTime range literals pin the interval to the DateTime subtype (tag 8, subtype 4).
        let ranges = vec![SearchFilterRange {
            property_name: "price".into(),
            op: leaph_gql::ast::CmpOp::Lt,
            value_expr: Expr::new(ExprKind::Literal(Value::DateTime(100, 0))),
        }];
        let params = BTreeMap::new();
        let interval =
            resolve_filtered_range_interval(graph_id, &store, label_id, "d", &ranges, &params)
                .expect("datetime range resolves");
        let (_property_id, _physical_index_id, low, high) =
            interval.expect("interval must be non-empty");
        assert_eq!(low, vec![8, 4]);
        assert_eq!(
            high,
            value_to_index_key_bytes(&Value::DateTime(100, 0))
                .unwrap()
                .unwrap()
        );
    }

    #[test]
    fn try_execute_gql_search_range_rejects_unsupported_domain_without_numeric_wording() {
        let (store, admin, graph_id) = catalog_test_support::setup_with_shard(ShardId::new(0));
        register_vector_index_for_test(&store, graph_id, VectorMetric::L2Squared);
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .unwrap();
        catalog_test_support::intern_property(&store, admin, catalog_test_support::GRAPH, "price");
        futures::executor::block_on(crate::index_catalog::create_test_property_index(
            graph_id,
            crate::index_ddl::IndexTarget {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "price".into(),
                edge_direction: None,
            },
        ))
        .expect("create price index");

        // Duration has no chronological total order in v1 and stays rejected; the error must
        // not claim the value was rejected for being non-numeric.
        let plan = non_leading_search_plan_with_property_filter_proof(filter_range_expr(
            "price",
            leaph_gql::ast::CmpOp::Ge,
            Value::Duration(1, 0),
        ));
        let result = pollster::block_on(try_execute_gql_search(
            SearchEntry {
                plan: &plan,
                graph_id,
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &RouterGraphStats::from_catalog(
                    graph_id,
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                ),
                store: &store,
                caller: Principal::anonymous(),
            },
            vector_search_unreachable(),
        ));
        let err = result.expect_err("duration range value must fail");
        assert!(
            err.to_string()
                .contains("SEARCH ... WHERE range value is not supported"),
            "unexpected error: {err}"
        );
        assert!(
            !err.to_string().contains("numeric"),
            "error must not mention numeric: {err}"
        );
    }

    #[test]
    fn try_execute_gql_search_mixed_gate_checked_before_candidate_lookup() {
        let (store, admin, graph_id) = catalog_test_support::setup_with_shard(ShardId::new(0));
        register_vector_index_for_test(&store, graph_id, VectorMetric::L2Squared);
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern label");
        catalog_test_support::intern_property(
            &store,
            admin,
            catalog_test_support::GRAPH,
            "category",
        );
        catalog_test_support::intern_property(&store, admin, catalog_test_support::GRAPH, "price");
        futures::executor::block_on(crate::index_catalog::create_test_property_index(
            graph_id,
            crate::index_ddl::IndexTarget {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "category".into(),
                edge_direction: None,
            },
        ))
        .expect("create category index");
        futures::executor::block_on(crate::index_catalog::create_test_property_index(
            graph_id,
            crate::index_ddl::IndexTarget {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "price".into(),
                edge_direction: None,
            },
        ))
        .expect("create price index");
        vector_index_catalog::set_vector_index_activation_state_for_test(
            graph_id,
            1,
            vector_index_catalog::VectorIndexActivationState::DispatchBlocked,
        )
        .unwrap();

        let filter = filter_mixed_expr(
            "category",
            Value::Text("doc".into()),
            "price",
            leaph_gql::ast::CmpOp::Ge,
            Value::Int64(5),
        );
        let plan = search_plan_with_filter(filter);
        let result = pollster::block_on(try_execute_gql_search(
            SearchEntry {
                plan: &plan,
                graph_id,
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &RouterGraphStats::from_catalog(
                    graph_id,
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                ),
                store: &store,
                caller: Principal::anonymous(),
            },
            vector_search_unreachable(),
        ));
        let err = result.expect_err("DispatchBlocked must fail before candidate lookup");
        assert!(
            err.to_string()
                .contains("vector dispatch activation blocked"),
            "expected activation blocked, got {err}"
        );
    }

    #[test]
    fn resolve_filtered_mixed_candidates_short_circuits_empty_two_sided_interval() {
        let (store, admin, graph_id) = catalog_test_support::setup_with_shard(ShardId::new(0));
        let label_id = store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern label");
        catalog_test_support::intern_property(
            &store,
            admin,
            catalog_test_support::GRAPH,
            "category",
        );
        catalog_test_support::intern_property(&store, admin, catalog_test_support::GRAPH, "price");
        futures::executor::block_on(crate::index_catalog::create_test_property_index(
            graph_id,
            crate::index_ddl::IndexTarget {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "category".into(),
                edge_direction: None,
            },
        ))
        .expect("create category index");
        futures::executor::block_on(crate::index_catalog::create_test_property_index(
            graph_id,
            crate::index_ddl::IndexTarget {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "price".into(),
                edge_direction: None,
            },
        ))
        .expect("create price index");

        let filter = SearchFilter::Mixed(
            vec![SearchFilterArm {
                property_name: "category".into(),
                value_expr: Expr::new(ExprKind::Literal(Value::Text("doc".into()))),
            }],
            vec![
                SearchFilterRange {
                    property_name: "price".into(),
                    op: leaph_gql::ast::CmpOp::Gt,
                    value_expr: Expr::new(ExprKind::Literal(Value::Int64(10))),
                },
                SearchFilterRange {
                    property_name: "price".into(),
                    op: leaph_gql::ast::CmpOp::Le,
                    value_expr: Expr::new(ExprKind::Literal(Value::Int64(10))),
                },
            ],
        );
        let params = BTreeMap::new();
        let candidates = pollster::block_on(resolve_filtered_candidates(
            graph_id, &store, label_id, "d", &filter, &params,
        ))
        .expect("resolve filtered candidates");
        assert!(
            candidates.is_empty(),
            "empty two-sided interval must yield no candidates"
        );
    }

    #[test]
    fn resolve_filtered_mixed_candidates_equal_inclusive_endpoint_is_non_empty() {
        let (store, admin, graph_id) = catalog_test_support::setup_with_shard(ShardId::new(0));
        let label_id = store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern label");
        catalog_test_support::intern_property(
            &store,
            admin,
            catalog_test_support::GRAPH,
            "category",
        );
        catalog_test_support::intern_property(&store, admin, catalog_test_support::GRAPH, "price");
        futures::executor::block_on(crate::index_catalog::create_test_property_index(
            graph_id,
            crate::index_ddl::IndexTarget {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "category".into(),
                edge_direction: None,
            },
        ))
        .expect("create category index");
        futures::executor::block_on(crate::index_catalog::create_test_property_index(
            graph_id,
            crate::index_ddl::IndexTarget {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "price".into(),
                edge_direction: None,
            },
        ))
        .expect("create price index");

        let filter = SearchFilter::Mixed(
            vec![SearchFilterArm {
                property_name: "category".into(),
                value_expr: Expr::new(ExprKind::Literal(Value::Text("doc".into()))),
            }],
            vec![
                SearchFilterRange {
                    property_name: "price".into(),
                    op: leaph_gql::ast::CmpOp::Ge,
                    value_expr: Expr::new(ExprKind::Literal(Value::Int64(5))),
                },
                SearchFilterRange {
                    property_name: "price".into(),
                    op: leaph_gql::ast::CmpOp::Le,
                    value_expr: Expr::new(ExprKind::Literal(Value::Int64(5))),
                },
            ],
        );
        let params = BTreeMap::new();
        let ranges = match &filter {
            SearchFilter::Mixed(_, ranges) => ranges,
            _ => panic!("expected Mixed filter"),
        };
        let interval =
            resolve_filtered_range_interval(graph_id, &store, label_id, "d", ranges, &params)
                .expect("resolve interval");
        let (_property_id, _physical_index_id, low, high) =
            interval.expect("equal inclusive endpoints must produce an interval");
        assert!(
            low < high,
            "[5, 5] inclusive endpoint must produce a non-empty half-open interval"
        );
    }

    #[test]
    fn resolve_filtered_mixed_candidates_intersects_mixed_numeric_widths() {
        let (store, admin, graph_id) = catalog_test_support::setup_with_shard(ShardId::new(0));
        let label_id = store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern label");
        catalog_test_support::intern_property(
            &store,
            admin,
            catalog_test_support::GRAPH,
            "category",
        );
        catalog_test_support::intern_property(&store, admin, catalog_test_support::GRAPH, "price");
        futures::executor::block_on(crate::index_catalog::create_test_property_index(
            graph_id,
            crate::index_ddl::IndexTarget {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "category".into(),
                edge_direction: None,
            },
        ))
        .expect("create category index");
        futures::executor::block_on(crate::index_catalog::create_test_property_index(
            graph_id,
            crate::index_ddl::IndexTarget {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "price".into(),
                edge_direction: None,
            },
        ))
        .expect("create price index");

        let filter = SearchFilter::Mixed(
            vec![SearchFilterArm {
                property_name: "category".into(),
                value_expr: Expr::new(ExprKind::Literal(Value::Text("doc".into()))),
            }],
            vec![
                SearchFilterRange {
                    property_name: "price".into(),
                    op: leaph_gql::ast::CmpOp::Ge,
                    value_expr: Expr::new(ExprKind::Literal(Value::Int64(5))),
                },
                SearchFilterRange {
                    property_name: "price".into(),
                    op: leaph_gql::ast::CmpOp::Lt,
                    value_expr: Expr::new(ExprKind::Literal(Value::Float64(10.0))),
                },
            ],
        );
        let params = BTreeMap::new();
        let ranges = match &filter {
            SearchFilter::Mixed(_, ranges) => ranges,
            _ => panic!("expected Mixed filter"),
        };
        let interval =
            resolve_filtered_range_interval(graph_id, &store, label_id, "d", ranges, &params)
                .expect("resolve interval");
        let (_property_id, _physical_index_id, low, high) =
            interval.expect("mixed widths must intersect");
        assert!(
            low < high,
            "mixed-width intersection for Slice 12 must be valid"
        );
    }

    #[test]
    fn try_execute_gql_search_mixed_two_sided_gate_checked_before_candidate_lookup() {
        let (store, admin, graph_id) = catalog_test_support::setup_with_shard(ShardId::new(0));
        register_vector_index_for_test(&store, graph_id, VectorMetric::L2Squared);
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern label");
        catalog_test_support::intern_property(
            &store,
            admin,
            catalog_test_support::GRAPH,
            "category",
        );
        catalog_test_support::intern_property(&store, admin, catalog_test_support::GRAPH, "price");
        futures::executor::block_on(crate::index_catalog::create_test_property_index(
            graph_id,
            crate::index_ddl::IndexTarget {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "category".into(),
                edge_direction: None,
            },
        ))
        .expect("create category index");
        futures::executor::block_on(crate::index_catalog::create_test_property_index(
            graph_id,
            crate::index_ddl::IndexTarget {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "price".into(),
                edge_direction: None,
            },
        ))
        .expect("create price index");
        vector_index_catalog::set_vector_index_activation_state_for_test(
            graph_id,
            1,
            vector_index_catalog::VectorIndexActivationState::DispatchBlocked,
        )
        .unwrap();

        let filter = filter_mixed_two_range_expr(
            "category",
            Value::Text("doc".into()),
            "price",
            leaph_gql::ast::CmpOp::Ge,
            Value::Int64(5),
            leaph_gql::ast::CmpOp::Lt,
            Value::Int64(10),
        );
        let plan = search_plan_with_filter(filter);
        let result = pollster::block_on(try_execute_gql_search(
            SearchEntry {
                plan: &plan,
                graph_id,
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &RouterGraphStats::from_catalog(
                    graph_id,
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                ),
                store: &store,
                caller: Principal::anonymous(),
            },
            vector_search_unreachable(),
        ));
        let err = result.expect_err("DispatchBlocked must fail before candidate lookup");
        assert!(
            err.to_string()
                .contains("vector dispatch activation blocked"),
            "expected activation blocked, got {err}"
        );
    }

    #[test]
    fn try_execute_gql_search_mixed_two_sided_rejects_missing_equality_index() {
        let (store, admin, graph_id) = catalog_test_support::setup();
        register_vector_index_for_test(&store, graph_id, VectorMetric::L2Squared);
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern label");
        catalog_test_support::intern_property(
            &store,
            admin,
            catalog_test_support::GRAPH,
            "category",
        );
        catalog_test_support::intern_property(&store, admin, catalog_test_support::GRAPH, "price");
        // Only the range index exists; category equality index is missing.
        futures::executor::block_on(crate::index_catalog::create_test_property_index(
            graph_id,
            crate::index_ddl::IndexTarget {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "price".into(),
                edge_direction: None,
            },
        ))
        .expect("create price index");

        let filter = filter_mixed_two_range_expr(
            "category",
            Value::Text("doc".into()),
            "price",
            leaph_gql::ast::CmpOp::Ge,
            Value::Int64(5),
            leaph_gql::ast::CmpOp::Lt,
            Value::Int64(10),
        );
        let plan = search_plan_with_filter(filter);
        let result = pollster::block_on(try_execute_gql_search(
            SearchEntry {
                plan: &plan,
                graph_id,
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &RouterGraphStats::from_catalog(
                    graph_id,
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                ),
                store: &store,
                caller: Principal::anonymous(),
            },
            vector_search_unreachable(),
        ));
        let err = result.expect_err("missing equality index must fail");
        assert!(
            err.to_string()
                .contains("requires one active vertex property index"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn try_execute_gql_search_mixed_two_sided_rejects_missing_range_index() {
        let (store, admin, graph_id) = catalog_test_support::setup();
        register_vector_index_for_test(&store, graph_id, VectorMetric::L2Squared);
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern label");
        catalog_test_support::intern_property(
            &store,
            admin,
            catalog_test_support::GRAPH,
            "category",
        );
        catalog_test_support::intern_property(&store, admin, catalog_test_support::GRAPH, "price");
        // Only the equality index exists; price range index is missing.
        futures::executor::block_on(crate::index_catalog::create_test_property_index(
            graph_id,
            crate::index_ddl::IndexTarget {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "category".into(),
                edge_direction: None,
            },
        ))
        .expect("create category index");

        let filter = filter_mixed_two_range_expr(
            "category",
            Value::Text("doc".into()),
            "price",
            leaph_gql::ast::CmpOp::Ge,
            Value::Int64(5),
            leaph_gql::ast::CmpOp::Lt,
            Value::Int64(10),
        );
        let plan = search_plan_with_filter(filter);
        let result = pollster::block_on(try_execute_gql_search(
            SearchEntry {
                plan: &plan,
                graph_id,
                params_blob: &[],
                mode: GqlExecutionMode::Query,
                stats: &RouterGraphStats::from_catalog(
                    graph_id,
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                    std::collections::BTreeSet::new(),
                ),
                store: &store,
                caller: Principal::anonymous(),
            },
            vector_search_unreachable(),
        ));
        let err = result.expect_err("missing range index must fail");
        assert!(
            err.to_string()
                .contains("requires one active vertex property index"),
            "unexpected error: {err}"
        );
    }

    fn filter_mixed_expr(
        eq_property: &str,
        eq_value: Value,
        range_property: &str,
        range_op: leaph_gql::ast::CmpOp,
        range_value: Value,
    ) -> Expr {
        filter_and_expr(
            filter_eq_expr(eq_property, eq_value),
            filter_range_expr(range_property, range_op, range_value),
        )
    }

    fn filter_mixed_two_range_expr(
        eq_property: &str,
        eq_value: Value,
        range_property: &str,
        lower_op: leaph_gql::ast::CmpOp,
        lower_value: Value,
        upper_op: leaph_gql::ast::CmpOp,
        upper_value: Value,
    ) -> Expr {
        filter_and_expr(
            filter_eq_expr(eq_property, eq_value),
            filter_and_expr(
                filter_range_expr(range_property, lower_op, lower_value),
                filter_range_expr(range_property, upper_op, upper_value),
            ),
        )
    }

    fn collect_candidates_with_pages(
        graph_id: GraphId,
        store: &RouterStore,
        label_id: VertexLabelId,
        pages: Vec<Vec<Vec<PostingHit>>>,
        filtered_hits: Vec<Vec<Vec<PostingHit>>>,
    ) -> Result<Vec<VectorSubject>, RouterError> {
        // `pages` and `filtered_hits` are modeled as target-then-page sequences. The helper
        // must track the current target and advance only after that target's iterator is empty,
        // because a target may contribute more than one page.
        let target_idx = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut page_iters: Vec<_> = pages.into_iter().map(IntoIterator::into_iter).collect();
        let mut filter_iters: Vec<_> = filtered_hits
            .into_iter()
            .map(IntoIterator::into_iter)
            .collect();
        pollster::block_on(collect_bounded_candidates_inner(
            graph_id,
            store,
            label_id,
            |_client, _after| {
                let idx = target_idx.load(std::sync::atomic::Ordering::SeqCst);
                let hits = page_iters[idx].next().unwrap_or_default();
                let done = page_iters[idx].len() == 0;
                std::future::ready(Ok(PostingHitPage {
                    hits,
                    next: None,
                    done,
                }))
            },
            |_client, _label_id, _hits| {
                let idx = target_idx.load(std::sync::atomic::Ordering::SeqCst);
                let filtered = filter_iters[idx].next().unwrap_or_default();
                if filter_iters[idx].len() == 0 {
                    target_idx.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                std::future::ready(Ok(filtered))
            },
        ))
    }

    fn store_with_one_index_canister() -> (RouterStore, Principal, GraphId) {
        let (store, admin, graph_id) = catalog_test_support::setup_with_shard(ShardId::new(0));
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .unwrap();
        catalog_test_support::intern_property(
            &store,
            admin,
            catalog_test_support::GRAPH,
            "category",
        );
        (store, admin, graph_id)
    }

    #[test]
    fn collect_bounded_candidates_rejects_4097th_subject() {
        let (store, _admin, graph_id) = store_with_one_index_canister();
        let label_id = VertexLabelId::from_raw(1);
        let mut page = Vec::new();
        for i in 0..=MAX_VECTOR_SEARCH_FILTER_CANDIDATES {
            page.push(PostingHit {
                shard_id: ShardId::new(0),
                vertex_id: i as u32,
            });
        }
        let err = collect_candidates_with_pages(
            graph_id,
            &store,
            label_id,
            vec![vec![page.clone()]],
            vec![vec![page]],
        )
        .expect_err("4097th distinct subject must fail");
        assert!(
            err.to_string().contains("candidate set exceeds maximum"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn collect_bounded_candidates_allows_exactly_4096_subjects() {
        let (store, _admin, graph_id) = store_with_one_index_canister();
        let label_id = VertexLabelId::from_raw(1);
        let mut page = Vec::new();
        for i in 0..MAX_VECTOR_SEARCH_FILTER_CANDIDATES {
            page.push(PostingHit {
                shard_id: ShardId::new(0),
                vertex_id: i as u32,
            });
        }
        let candidates = collect_candidates_with_pages(
            graph_id,
            &store,
            label_id,
            vec![vec![page.clone()]],
            vec![vec![page]],
        )
        .expect("4096 distinct subjects must succeed");
        assert_eq!(candidates.len(), MAX_VECTOR_SEARCH_FILTER_CANDIDATES);
    }

    #[test]
    fn collect_bounded_candidates_label_filter_happens_before_counting() {
        let (store, _admin, graph_id) = store_with_one_index_canister();
        let label_id = VertexLabelId::from_raw(1);
        // Raw page carries 4097 hits, but all but 4096 are filtered out by label filtering
        // before counting.
        let mut page = Vec::new();
        for i in 0..=MAX_VECTOR_SEARCH_FILTER_CANDIDATES {
            page.push(PostingHit {
                shard_id: ShardId::new(0),
                vertex_id: i as u32,
            });
        }
        let filtered: Vec<PostingHit> = page
            .iter()
            .take(MAX_VECTOR_SEARCH_FILTER_CANDIDATES)
            .copied()
            .collect();
        let candidates = collect_candidates_with_pages(
            graph_id,
            &store,
            label_id,
            vec![vec![page]],
            vec![vec![filtered]],
        )
        .expect("label-filtered survivors must fit the bound");
        assert_eq!(candidates.len(), MAX_VECTOR_SEARCH_FILTER_CANDIDATES);
    }

    fn store_with_two_index_canisters() -> (RouterStore, Principal, GraphId) {
        let (store, admin, graph_id) = catalog_test_support::setup();
        let make_principal = |seed: u8| {
            let mut bytes = [seed; 29];
            bytes[0] = seed + 10;
            Principal::from_slice(&bytes)
        };
        futures::executor::block_on(store.admin_register_shard(
            admin,
            crate::types::AdminRegisterShardArgs {
                shard_id: ShardId::new(0),
                graph_canister: make_principal(1),
                logical_graph_name: catalog_test_support::GRAPH.into(),
            },
        ))
        .unwrap();
        futures::executor::block_on(store.admin_attach_index_shard(
            admin,
            crate::types::AdminAttachIndexShardArgs {
                logical_graph_name: catalog_test_support::GRAPH.into(),
                shard_id: ShardId::new(0),
                index_canister: make_principal(2),
            },
        ))
        .expect("attach index");
        futures::executor::block_on(store.admin_register_shard(
            admin,
            crate::types::AdminRegisterShardArgs {
                shard_id: ShardId::new(1),
                graph_canister: make_principal(3),
                logical_graph_name: catalog_test_support::GRAPH.into(),
            },
        ))
        .unwrap();
        futures::executor::block_on(store.admin_attach_index_shard(
            admin,
            crate::types::AdminAttachIndexShardArgs {
                logical_graph_name: catalog_test_support::GRAPH.into(),
                shard_id: ShardId::new(1),
                index_canister: make_principal(4),
            },
        ))
        .expect("attach index");
        (store, admin, graph_id)
    }

    #[test]
    fn collect_bounded_candidates_resets_cursor_across_targets() {
        let (store, _admin, graph_id) = store_with_two_index_canisters();
        let label_id = VertexLabelId::from_raw(1);
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_clone = calls.clone();
        let result = pollster::block_on(collect_bounded_candidates_inner(
            graph_id,
            &store,
            label_id,
            |_client, after| {
                let calls = calls_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                assert!(
                    after.is_none(),
                    "each target must start from a fresh cursor, got {after:?}"
                );
                std::future::ready(Ok(PostingHitPage {
                    hits: vec![PostingHit {
                        shard_id: ShardId::new(0),
                        vertex_id: calls as u32 + 1,
                    }],
                    next: Some(PropertyPostingCursor {
                        value: vec![1],
                        shard_id: ShardId::new(0),
                        vertex_id: 1,
                    }),
                    done: true,
                }))
            },
            |_client, _label_id, hits| std::future::ready(Ok(hits)),
        ));
        assert_eq!(result.unwrap().len(), 2);
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "cursor must reset so each target gets its own call"
        );
    }

    #[test]
    fn collect_bounded_candidates_dedups_across_targets() {
        let (store, _admin, graph_id) = store_with_two_index_canisters();
        let label_id = VertexLabelId::from_raw(1);
        let hits = vec![PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 7,
        }];
        let candidates = collect_candidates_with_pages(
            graph_id,
            &store,
            label_id,
            vec![vec![hits.clone()], vec![hits.clone()]],
            vec![vec![hits.clone()], vec![hits.clone()]],
        )
        .expect("dedup across targets");
        assert_eq!(candidates.len(), 1);
    }

    #[test]
    fn collect_bounded_candidates_continues_past_first_page() {
        let (store, _admin, graph_id) = store_with_one_index_canister();
        let label_id = VertexLabelId::from_raw(1);
        let cursor = PropertyPostingCursor {
            value: vec![1],
            shard_id: ShardId::new(0),
            vertex_id: 0,
        };
        let mut saw_after = false;
        let result = pollster::block_on(collect_bounded_candidates_inner(
            graph_id,
            &store,
            label_id,
            |_client, after| {
                if after.is_some() {
                    saw_after = true;
                    return std::future::ready(Ok(PostingHitPage {
                        hits: vec![PostingHit {
                            shard_id: ShardId::new(0),
                            vertex_id: 2,
                        }],
                        next: None,
                        done: true,
                    }));
                }
                std::future::ready(Ok(PostingHitPage {
                    hits: vec![PostingHit {
                        shard_id: ShardId::new(0),
                        vertex_id: 1,
                    }],
                    next: Some(cursor.clone()),
                    done: false,
                }))
            },
            |_client, _label_id, hits| std::future::ready(Ok(hits)),
        ))
        .expect("multi-page continuation");
        assert!(
            saw_after,
            "second call must receive the cursor from the first page"
        );
        assert_eq!(result.len(), 2);
    }

    // --- ADR 0034: equality-disjunction collector contract tests ---

    #[derive(Clone)]
    struct MockDisjunctionClient {
        calls:
            std::sync::Arc<std::sync::Mutex<Vec<(EqualOrRangeKey, Option<PropertyPostingCursor>)>>>,
        pages_by_value: std::collections::BTreeMap<Vec<u8>, Vec<PostingHitPage>>,
        pages_by_interval:
            std::collections::BTreeMap<(PropertyId, Vec<u8>, Vec<u8>), Vec<PostingHitPage>>,
        next_index:
            std::sync::Arc<std::sync::Mutex<std::collections::BTreeMap<EqualOrRangeKey, usize>>>,
        label_filter: fn(Vec<PostingHit>) -> Vec<PostingHit>,
    }

    #[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
    enum EqualOrRangeKey {
        Equal(Vec<u8>),
        Range(PropertyId, Vec<u8>, Vec<u8>),
    }

    impl Default for MockDisjunctionClient {
        fn default() -> Self {
            Self {
                calls: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
                pages_by_value: std::collections::BTreeMap::new(),
                pages_by_interval: std::collections::BTreeMap::new(),
                next_index: std::sync::Arc::new(std::sync::Mutex::new(
                    std::collections::BTreeMap::new(),
                )),
                label_filter: |hits| hits,
            }
        }
    }

    impl MockDisjunctionClient {
        fn with_pages(
            pages_by_value: std::collections::BTreeMap<Vec<u8>, Vec<PostingHitPage>>,
        ) -> Self {
            Self {
                calls: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
                pages_by_value,
                pages_by_interval: std::collections::BTreeMap::new(),
                next_index: std::sync::Arc::new(std::sync::Mutex::new(
                    std::collections::BTreeMap::new(),
                )),
                label_filter: |hits| hits,
            }
        }

        fn with_interval_pages(
            pages_by_interval: std::collections::BTreeMap<
                (PropertyId, Vec<u8>, Vec<u8>),
                Vec<PostingHitPage>,
            >,
        ) -> Self {
            Self {
                calls: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
                pages_by_value: std::collections::BTreeMap::new(),
                pages_by_interval,
                next_index: std::sync::Arc::new(std::sync::Mutex::new(
                    std::collections::BTreeMap::new(),
                )),
                label_filter: |hits| hits,
            }
        }

        fn with_mixed_pages(
            pages_by_value: std::collections::BTreeMap<Vec<u8>, Vec<PostingHitPage>>,
            pages_by_interval: std::collections::BTreeMap<
                (PropertyId, Vec<u8>, Vec<u8>),
                Vec<PostingHitPage>,
            >,
        ) -> Self {
            Self {
                calls: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
                pages_by_value,
                pages_by_interval,
                next_index: std::sync::Arc::new(std::sync::Mutex::new(
                    std::collections::BTreeMap::new(),
                )),
                label_filter: |hits| hits,
            }
        }

        fn call_count(&self) -> usize {
            self.calls.lock().unwrap().len()
        }
    }

    impl DisjunctionLookup for MockDisjunctionClient {
        async fn lookup_equal_page(
            &self,
            _physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId,
            _property_id: u32,
            value: Vec<u8>,
            after: Option<PropertyPostingCursor>,
            _limit: u32,
        ) -> Result<PostingHitPage, String> {
            let key = EqualOrRangeKey::Equal(value.clone());
            self.calls.lock().unwrap().push((key.clone(), after));
            let idx = {
                let mut map = self.next_index.lock().unwrap();
                let entry = map.entry(key).or_insert(0);
                let i = *entry;
                *entry += 1;
                i
            };
            let page = self
                .pages_by_value
                .get(&value)
                .and_then(|pages| pages.get(idx))
                .cloned()
                .unwrap_or(PostingHitPage {
                    hits: vec![],
                    next: None,
                    done: true,
                });
            Ok(page)
        }

        async fn lookup_range_page(
            &self,
            _physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId,
            property_id: u32,
            range: gleaph_graph_kernel::index::PostingRangeRequest,
            after: Option<PropertyPostingCursor>,
            _limit: u32,
        ) -> Result<PostingHitPage, String> {
            let key = match range {
                gleaph_graph_kernel::index::PostingRangeRequest::Between { low, high } => {
                    EqualOrRangeKey::Range(
                        PropertyId::from_raw(property_id),
                        low.clone(),
                        high.clone(),
                    )
                }
                _ => return Err("mock only supports Between range requests".into()),
            };
            self.calls.lock().unwrap().push((key.clone(), after));
            let idx = {
                let mut map = self.next_index.lock().unwrap();
                let entry = map.entry(key.clone()).or_insert(0);
                let i = *entry;
                *entry += 1;
                i
            };
            let page = match &key {
                EqualOrRangeKey::Range(property_id, low, high) => self
                    .pages_by_interval
                    .get(&(*property_id, low.clone(), high.clone()))
                    .and_then(|pages| pages.get(idx))
                    .cloned(),
                EqualOrRangeKey::Equal(_) => None,
            }
            .unwrap_or(PostingHitPage {
                hits: vec![],
                next: None,
                done: true,
            });
            Ok(page)
        }

        async fn filter_hits_by_label(
            &self,
            _vertex_label_id: u32,
            hits: Vec<PostingHit>,
        ) -> Result<Vec<PostingHit>, String> {
            Ok((self.label_filter)(hits))
        }
    }

    #[test]
    fn collect_range_disjunction_unions_intervals_and_dedupes() {
        let interval_a = (vec![10u8], vec![20u8]);
        let interval_b = (vec![15u8], vec![25u8]);
        let merged = (vec![10u8], vec![25u8]);
        let shared = PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 100,
        };
        let only_a = PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 101,
        };
        let only_b = PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 102,
        };

        // The mock is keyed on the merged interval: the collector must normalize overlapping
        // inputs into one lookup.
        let client =
            MockDisjunctionClient::with_interval_pages(std::collections::BTreeMap::from([(
                (PropertyId::from_raw(7), merged.0.clone(), merged.1.clone()),
                vec![PostingHitPage {
                    hits: vec![shared, only_a, only_b],
                    next: None,
                    done: true,
                }],
            )]));

        let result = pollster::block_on(collect_bounded_candidates_range_disjunction(
            vec![client.clone()],
            VertexLabelId::from_raw(1),
            PropertyId::from_raw(7),
            vec![interval_a.clone(), interval_b.clone()],
        ))
        .expect("range disjunction union with dedup");

        let ids: Vec<u32> = result
            .into_iter()
            .map(|s| match s {
                VectorSubject::Vertex { vertex_id, .. } => vertex_id,
            })
            .collect();
        assert_eq!(ids.len(), 3);
        assert!(ids.contains(&100));
        assert!(ids.contains(&101));
        assert!(ids.contains(&102));
        assert_eq!(
            client.call_count(),
            1,
            "overlapping intervals must be merged into one lookup"
        );
    }

    #[test]
    fn merge_encoded_intervals_drops_empty_and_sorts_unordered() {
        let intervals = vec![
            (vec![20u8], vec![10u8]), // empty, dropped
            (vec![30u8], vec![40u8]),
            (vec![5u8], vec![15u8]),
        ];
        assert_eq!(
            merge_encoded_intervals(intervals),
            vec![(vec![5u8], vec![15u8]), (vec![30u8], vec![40u8])]
        );
    }

    #[test]
    fn merge_encoded_intervals_merges_overlapping_touching_and_contained() {
        let intervals = vec![
            (vec![10u8], vec![20u8]),
            (vec![15u8], vec![25u8]), // overlaps
            (vec![22u8], vec![24u8]), // contained
            (vec![25u8], vec![30u8]), // touches at boundary and merges
            (vec![50u8], vec![60u8]), // disjoint
        ];
        assert_eq!(
            merge_encoded_intervals(intervals),
            vec![(vec![10u8], vec![30u8]), (vec![50u8], vec![60u8]),]
        );
    }

    #[test]
    fn merge_encoded_intervals_dedupes_duplicates() {
        let intervals = vec![
            (vec![1u8], vec![2u8]),
            (vec![1u8], vec![2u8]),
            (vec![3u8], vec![4u8]),
        ];
        assert_eq!(
            merge_encoded_intervals(intervals),
            vec![(vec![1u8], vec![2u8]), (vec![3u8], vec![4u8])]
        );
    }

    #[test]
    fn merge_encoded_intervals_returns_empty_when_all_empty() {
        assert!(
            merge_encoded_intervals(vec![(vec![5u8], vec![5u8]), (vec![10u8], vec![10u8]),])
                .is_empty()
        );
    }

    #[test]
    fn collect_range_disjunction_rejects_4097th_subject() {
        let mut page = Vec::new();
        for i in 0..=MAX_VECTOR_SEARCH_FILTER_CANDIDATES {
            page.push(PostingHit {
                shard_id: ShardId::new(0),
                vertex_id: i as u32,
            });
        }
        let interval = (vec![1u8], vec![2u8]);
        let client =
            MockDisjunctionClient::with_interval_pages(std::collections::BTreeMap::from([(
                (
                    PropertyId::from_raw(7),
                    interval.0.clone(),
                    interval.1.clone(),
                ),
                vec![PostingHitPage {
                    hits: page,
                    next: None,
                    done: true,
                }],
            )]));

        let err = pollster::block_on(collect_bounded_candidates_range_disjunction(
            vec![client],
            VertexLabelId::from_raw(1),
            PropertyId::from_raw(7),
            vec![interval],
        ))
        .expect_err("4097th distinct subject must fail");
        assert!(
            err.to_string().contains("produced more than"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn collect_disjunction_unions_values_and_dedupes_across_arms() {
        let value_a = vec![1u8];
        let value_b = vec![2u8];
        let shared = PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 100,
        };
        let only_a = PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 101,
        };
        let only_b = PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 102,
        };
        let client = MockDisjunctionClient::with_pages(std::collections::BTreeMap::from([
            (
                value_a.clone(),
                vec![PostingHitPage {
                    hits: vec![shared, only_a],
                    next: None,
                    done: true,
                }],
            ),
            (
                value_b.clone(),
                vec![PostingHitPage {
                    hits: vec![shared, only_b],
                    next: None,
                    done: true,
                }],
            ),
        ]));

        let result = pollster::block_on(collect_bounded_candidates_equal_disjunction(
            vec![client],
            VertexLabelId::from_raw(1),
            vec![
                (PropertyId::from_raw(7), value_a),
                (PropertyId::from_raw(7), value_b),
            ],
        ))
        .expect("union with dedup");

        let ids: Vec<u32> = result
            .into_iter()
            .map(|s| match s {
                VectorSubject::Vertex { vertex_id, .. } => vertex_id,
            })
            .collect();
        assert_eq!(ids.len(), 3);
        assert!(ids.contains(&100));
        assert!(ids.contains(&101));
        assert!(ids.contains(&102));
    }

    #[test]
    fn collect_disjunction_continues_past_empty_non_terminal_page() {
        let value = vec![1u8];
        let cursor = PropertyPostingCursor {
            value: value.clone(),
            shard_id: ShardId::new(0),
            vertex_id: 0,
        };
        let client = MockDisjunctionClient::with_pages(std::collections::BTreeMap::from([(
            value.clone(),
            vec![
                PostingHitPage {
                    hits: vec![],
                    next: Some(cursor.clone()),
                    done: false,
                },
                PostingHitPage {
                    hits: vec![PostingHit {
                        shard_id: ShardId::new(0),
                        vertex_id: 42,
                    }],
                    next: None,
                    done: true,
                },
            ],
        )]));

        let result = pollster::block_on(collect_bounded_candidates_equal_disjunction(
            vec![client],
            VertexLabelId::from_raw(1),
            vec![(PropertyId::from_raw(7), value)],
        ))
        .expect("empty non-terminal page must not stop the scan");

        assert_eq!(result.len(), 1);
        assert_eq!(
            result[0],
            VectorSubject::Vertex {
                shard_id: ShardId::new(0),
                vertex_id: 42,
            }
        );
    }

    #[test]
    fn collect_disjunction_rejects_4097th_distinct_subject() {
        let value = vec![1u8];
        let mut hits = Vec::new();
        for i in 0..=MAX_VECTOR_SEARCH_FILTER_CANDIDATES {
            hits.push(PostingHit {
                shard_id: ShardId::new(0),
                vertex_id: i as u32,
            });
        }
        let client = MockDisjunctionClient::with_pages(std::collections::BTreeMap::from([(
            value.clone(),
            vec![PostingHitPage {
                hits,
                next: None,
                done: true,
            }],
        )]));

        let err = pollster::block_on(collect_bounded_candidates_equal_disjunction(
            vec![client],
            VertexLabelId::from_raw(1),
            vec![(PropertyId::from_raw(7), value)],
        ))
        .expect_err("4097th distinct subject must fail");
        assert!(
            err.to_string()
                .contains("produced more than 4096 candidates"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn collect_disjunction_label_filter_happens_before_counting() {
        let value = vec![1u8];
        let mut hits = Vec::new();
        for i in 0..=MAX_VECTOR_SEARCH_FILTER_CANDIDATES {
            hits.push(PostingHit {
                shard_id: ShardId::new(0),
                vertex_id: i as u32,
            });
        }

        fn keep_first_4096(hits: Vec<PostingHit>) -> Vec<PostingHit> {
            hits.into_iter()
                .take(MAX_VECTOR_SEARCH_FILTER_CANDIDATES)
                .collect()
        }

        let client = MockDisjunctionClient {
            calls: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            pages_by_value: std::collections::BTreeMap::from([(
                value.clone(),
                vec![PostingHitPage {
                    hits,
                    next: None,
                    done: true,
                }],
            )]),
            pages_by_interval: std::collections::BTreeMap::new(),
            next_index: std::sync::Arc::new(std::sync::Mutex::new(
                std::collections::BTreeMap::new(),
            )),
            label_filter: keep_first_4096,
        };

        let result = pollster::block_on(collect_bounded_candidates_equal_disjunction(
            vec![client],
            VertexLabelId::from_raw(1),
            vec![(PropertyId::from_raw(7), value)],
        ))
        .expect("label filtering must keep the candidate count at 4096");
        assert_eq!(result.len(), MAX_VECTOR_SEARCH_FILTER_CANDIDATES);
    }

    #[test]
    fn collect_disjunction_deduplicates_runtime_equal_values_before_lookup() {
        let value = vec![1u8];
        let hit = PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 55,
        };
        let client = MockDisjunctionClient::with_pages(std::collections::BTreeMap::from([(
            value.clone(),
            vec![PostingHitPage {
                hits: vec![hit],
                next: None,
                done: true,
            }],
        )]));

        let result = pollster::block_on(collect_bounded_candidates_equal_disjunction(
            vec![client.clone()],
            VertexLabelId::from_raw(1),
            vec![
                (PropertyId::from_raw(7), value.clone()),
                (PropertyId::from_raw(7), value.clone()),
                (PropertyId::from_raw(7), value.clone()),
            ],
        ))
        .expect("duplicate runtime values must be unioned once");

        assert_eq!(result.len(), 1);
        assert_eq!(
            client.call_count(),
            1,
            "only one lookup per distinct encoded value"
        );
    }

    #[test]
    fn collect_disjunction_resets_cursor_per_source_for_same_value() {
        let value = vec![7u8];

        // Source A exposes one subject.
        let client_a = MockDisjunctionClient::with_pages(std::collections::BTreeMap::from([(
            value.clone(),
            vec![PostingHitPage {
                hits: vec![PostingHit {
                    shard_id: ShardId::new(0),
                    vertex_id: 10,
                }],
                next: None,
                done: true,
            }],
        )]));

        // Source B exposes a different subject, and starts its own walk from `None` even though
        // the same encoded value is being queried.
        let client_b = MockDisjunctionClient::with_pages(std::collections::BTreeMap::from([(
            value.clone(),
            vec![PostingHitPage {
                hits: vec![PostingHit {
                    shard_id: ShardId::new(1),
                    vertex_id: 20,
                }],
                next: None,
                done: true,
            }],
        )]));

        let result = pollster::block_on(collect_bounded_candidates_equal_disjunction(
            vec![client_a.clone(), client_b.clone()],
            VertexLabelId::from_raw(1),
            vec![(PropertyId::from_raw(7), value)],
        ))
        .expect("per-source cursor must be independent");

        assert_eq!(result.len(), 2);
        let ids: std::collections::HashSet<_> = result
            .iter()
            .map(|s| match s {
                VectorSubject::Vertex { vertex_id, .. } => *vertex_id,
            })
            .collect();
        assert!(ids.contains(&10));
        assert!(ids.contains(&20));

        // Both clients should have received exactly one call, and the second call must start
        // from `None` even though the first source already completed the same value.
        let a_calls = client_a.calls.lock().unwrap();
        let b_calls = client_b.calls.lock().unwrap();
        assert_eq!(a_calls.len(), 1, "source A sees one lookup");
        assert_eq!(b_calls.len(), 1, "source B sees one lookup");
        assert_eq!(a_calls[0].1, None, "source A starts from None");
        assert_eq!(
            b_calls[0].1, None,
            "source B starts from None independently"
        );
    }

    #[test]
    fn collect_disjunction_source_order_independence() {
        let value_a = vec![1u8];
        let value_b = vec![2u8];
        let hit_a = PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 10,
        };
        let hit_b = PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 20,
        };

        let client_a = MockDisjunctionClient::with_pages(std::collections::BTreeMap::from([(
            value_a.clone(),
            vec![PostingHitPage {
                hits: vec![hit_a],
                next: None,
                done: true,
            }],
        )]));
        let client_b = MockDisjunctionClient::with_pages(std::collections::BTreeMap::from([(
            value_b.clone(),
            vec![PostingHitPage {
                hits: vec![hit_b],
                next: None,
                done: true,
            }],
        )]));

        let result_ab = pollster::block_on(collect_bounded_candidates_equal_disjunction(
            vec![client_a.clone(), client_b.clone()],
            VertexLabelId::from_raw(1),
            vec![
                (PropertyId::from_raw(7), value_a.clone()),
                (PropertyId::from_raw(7), value_b.clone()),
            ],
        ))
        .expect("order AB");

        // Use fresh mock clients for the second run so that per-source paging state is not
        // carried over from the first run.
        let client_c = MockDisjunctionClient::with_pages(std::collections::BTreeMap::from([(
            value_a.clone(),
            vec![PostingHitPage {
                hits: vec![hit_a],
                next: None,
                done: true,
            }],
        )]));
        let client_d = MockDisjunctionClient::with_pages(std::collections::BTreeMap::from([(
            value_b.clone(),
            vec![PostingHitPage {
                hits: vec![hit_b],
                next: None,
                done: true,
            }],
        )]));

        let result_ba = pollster::block_on(collect_bounded_candidates_equal_disjunction(
            vec![client_d, client_c],
            VertexLabelId::from_raw(1),
            vec![
                (PropertyId::from_raw(7), value_b.clone()),
                (PropertyId::from_raw(7), value_a.clone()),
            ],
        ))
        .expect("order BA");

        let set_ab: std::collections::HashSet<_> = result_ab.into_iter().collect();
        let set_ba: std::collections::HashSet<_> = result_ba.into_iter().collect();
        assert_eq!(
            set_ab, set_ba,
            "union result set must be independent of source order"
        );
    }

    #[test]
    fn collect_disjunction_same_value_different_property_generates_two_sources() {
        let value = vec![1u8];
        let hit = PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 10,
        };

        let client = MockDisjunctionClient::with_pages(std::collections::BTreeMap::from([(
            value.clone(),
            vec![PostingHitPage {
                hits: vec![hit],
                next: None,
                done: true,
            }],
        )]));

        let result = pollster::block_on(collect_bounded_candidates_equal_disjunction(
            vec![client.clone()],
            VertexLabelId::from_raw(1),
            vec![
                (PropertyId::from_raw(7), value.clone()),
                (PropertyId::from_raw(8), value.clone()),
            ],
        ))
        .expect("same value across two properties");

        assert_eq!(
            result.len(),
            1,
            "identical hit from two properties dedupes to one subject"
        );
        // The single index target must be queried once for each distinct `(property_id, encoded_value)`
        // source, even though the encoded value is identical.
        assert_eq!(
            client.call_count(),
            2,
            "two distinct sources must each be queried once"
        );
    }

    #[test]
    fn collect_range_disjunction_cross_property_merges_within_property_not_across() {
        // Two properties, each with two touching intervals that should merge within the property.
        // The two properties are given *identical* encoded merged intervals so that if the mock key
        // ignored property_id it would return the same page twice and collapse the result to one
        // subject. This test proves that source identity includes the property id.
        let prop_a = PropertyId::from_raw(1);
        let prop_b = PropertyId::from_raw(2);
        let label = VertexLabelId::from_raw(1);

        // Same merged bounds for both properties: (0..20)
        let merged = (vec![0u8], vec![20u8]);

        let hit_a = PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 1,
        };
        let hit_b = PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 2,
        };

        let mut pages_by_interval: std::collections::BTreeMap<
            (PropertyId, Vec<u8>, Vec<u8>),
            Vec<PostingHitPage>,
        > = std::collections::BTreeMap::new();
        pages_by_interval.insert(
            (prop_a, merged.0.clone(), merged.1.clone()),
            vec![PostingHitPage {
                hits: vec![hit_a],
                next: None,
                done: true,
            }],
        );
        pages_by_interval.insert(
            (prop_b, merged.0.clone(), merged.1.clone()),
            vec![PostingHitPage {
                hits: vec![hit_b],
                next: None,
                done: true,
            }],
        );

        let client = MockDisjunctionClient::with_interval_pages(pages_by_interval);

        // Both properties are given touching intervals that merge to the same encoded bounds
        // (0..20). The mock stores a separate page per `(property_id, low, high)` key, so the
        // collector must perform two distinct lookups to return both subjects; this proves source
        // identity includes the property id.
        let interval_a1 = (vec![0u8], vec![10u8]);
        let interval_a2 = (vec![10u8], vec![20u8]);

        let result =
            pollster::block_on(collect_bounded_candidates_range_disjunction_multi_property(
                vec![client.clone()],
                label,
                vec![
                    (prop_a, interval_a1.clone()),
                    (prop_a, interval_a2.clone()),
                    (prop_b, interval_a1.clone()),
                    (prop_b, interval_a2.clone()),
                ],
            ))
            .expect("cross-property range disjunction with shared bounds");

        assert_eq!(
            result.len(),
            2,
            "two distinct properties must produce two distinct subjects"
        );
        assert_eq!(
            client.call_count(),
            2,
            "cross-property sources with identical bounds must be distinct lookups"
        );
    }

    #[test]
    fn collect_range_disjunction_label_filter_happens_before_counting() {
        let interval = (vec![1u8], vec![2u8]);
        let included = PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 1,
        };
        let excluded = PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 2,
        };
        let mut client =
            MockDisjunctionClient::with_interval_pages(std::collections::BTreeMap::from([(
                (
                    PropertyId::from_raw(7),
                    interval.0.clone(),
                    interval.1.clone(),
                ),
                vec![PostingHitPage {
                    hits: vec![included, excluded],
                    next: None,
                    done: true,
                }],
            )]));
        client.label_filter = |hits| hits.into_iter().filter(|h| h.vertex_id != 2).collect();

        let result = pollster::block_on(collect_bounded_candidates_range_disjunction(
            vec![client],
            VertexLabelId::from_raw(1),
            PropertyId::from_raw(7),
            vec![interval],
        ))
        .expect("label filter before count");

        assert_eq!(result.len(), 1);
        assert!(matches!(
            result[0],
            VectorSubject::Vertex { vertex_id: 1, .. }
        ));
    }

    #[test]
    fn collect_range_disjunction_endpoint_strictness_merges_touching_intervals_to_one_lookup() {
        // [0,10) and [10,20) are adjacent in encoded half-open space. They merge to [0,20),
        // proving the boundary is preserved while the lookup count drops to one.
        let interval_a = (vec![0u8], vec![10u8]);
        let interval_b = (vec![10u8], vec![20u8]);
        let merged = (vec![0u8], vec![20u8]);
        let hit_a = PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 1,
        };
        let hit_b = PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 2,
        };
        let client =
            MockDisjunctionClient::with_interval_pages(std::collections::BTreeMap::from([(
                (PropertyId::from_raw(7), merged.0.clone(), merged.1.clone()),
                vec![PostingHitPage {
                    hits: vec![hit_a, hit_b],
                    next: None,
                    done: true,
                }],
            )]));

        let result = pollster::block_on(collect_bounded_candidates_range_disjunction(
            vec![client.clone()],
            VertexLabelId::from_raw(1),
            PropertyId::from_raw(7),
            vec![interval_a.clone(), interval_b.clone()],
        ))
        .expect("touching interval merge");

        assert_eq!(result.len(), 2);
        assert_eq!(
            client.call_count(),
            1,
            "touching half-open intervals must merge into a single lookup"
        );
    }

    #[test]
    fn collect_range_disjunction_mixed_width_intervals_normalize_correctly() {
        // Canonical numeric keys are normalized decimal encodings, not raw width-prefixed values.
        // Intervals from different scalar magnitudes can have different byte lengths and remain
        // disjoint in encoded order; the merge helper must operate on those canonical encoded bounds.
        let int32_le_negative =
            leaph_gql::value_index_key::range_bounds(&Value::Int32(-1), leaph_gql::ast::CmpOp::Le)
                .expect("Int32 negative upper bound");
        let int64_ge_zero =
            leaph_gql::value_index_key::range_bounds(&Value::Int64(0), leaph_gql::ast::CmpOp::Ge)
                .expect("Int64 zero lower bound");

        // The negative interval ends strictly before the non-negative interval starts.
        assert!(
            int32_le_negative.1.as_slice() < int64_ge_zero.0.as_slice(),
            "negative encoded upper bound must precede non-negative encoded lower bound"
        );

        let hit_negative = PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 1,
        };
        let hit_non_negative = PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 2,
        };
        let client =
            MockDisjunctionClient::with_interval_pages(std::collections::BTreeMap::from([
                (
                    (
                        PropertyId::from_raw(7),
                        int32_le_negative.0.clone(),
                        int32_le_negative.1.clone(),
                    ),
                    vec![PostingHitPage {
                        hits: vec![hit_negative],
                        next: None,
                        done: true,
                    }],
                ),
                (
                    (
                        PropertyId::from_raw(7),
                        int64_ge_zero.0.clone(),
                        int64_ge_zero.1.clone(),
                    ),
                    vec![PostingHitPage {
                        hits: vec![hit_non_negative],
                        next: None,
                        done: true,
                    }],
                ),
            ]));

        let result = pollster::block_on(collect_bounded_candidates_range_disjunction(
            vec![client.clone()],
            VertexLabelId::from_raw(1),
            PropertyId::from_raw(7),
            vec![int32_le_negative, int64_ge_zero],
        ))
        .expect("mixed-width interval normalization");

        assert_eq!(result.len(), 2);
        assert_eq!(
            client.call_count(),
            2,
            "canonical numeric intervals of different encoded lengths must not merge across a gap"
        );
    }

    #[test]
    fn collect_range_disjunction_accepts_exactly_4096_subjects() {
        let mut hits = Vec::with_capacity(MAX_VECTOR_SEARCH_FILTER_CANDIDATES);
        for i in 0..MAX_VECTOR_SEARCH_FILTER_CANDIDATES {
            hits.push(PostingHit {
                shard_id: ShardId::new(0),
                vertex_id: i as u32,
            });
        }
        let interval = (vec![1u8], vec![2u8]);
        let client =
            MockDisjunctionClient::with_interval_pages(std::collections::BTreeMap::from([(
                (
                    PropertyId::from_raw(7),
                    interval.0.clone(),
                    interval.1.clone(),
                ),
                vec![PostingHitPage {
                    hits,
                    next: None,
                    done: true,
                }],
            )]));

        let result = pollster::block_on(collect_bounded_candidates_range_disjunction(
            vec![client],
            VertexLabelId::from_raw(1),
            PropertyId::from_raw(7),
            vec![interval],
        ))
        .expect("exactly 4096 subjects must be accepted");
        assert_eq!(result.len(), MAX_VECTOR_SEARCH_FILTER_CANDIDATES);
    }

    // --- ADR 0034: heterogeneous equality/range disjunction contract tests ---

    #[test]
    fn resolve_disjunction_sources_preflight_missing_later_arm() {
        let (store, admin, graph_id) = catalog_test_support::setup();
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern Document");
        catalog_test_support::intern_property(&store, admin, catalog_test_support::GRAPH, "price");
        catalog_test_support::intern_property(&store, admin, catalog_test_support::GRAPH, "rating");
        futures::executor::block_on(crate::index_catalog::create_test_property_index(
            graph_id,
            crate::index_ddl::IndexTarget {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                label: "Document".into(),
                property: "price".into(),
                edge_direction: None,
            },
        ))
        .expect("create price index");

        let label_id = store
            .lookup_vertex_label_id(graph_id, "Document")
            .expect("lookup Document label");
        let params = BTreeMap::new();
        let filter = filter_or_expr(
            filter_range_expr("rating", leaph_gql::ast::CmpOp::Ge, Value::Int64(4)),
            filter_range_expr("price", leaph_gql::ast::CmpOp::Lt, Value::Int64(10)),
        );
        let arms = match extract_search_filter("d", &filter).expect("filter shape") {
            SearchFilter::Disjunction(arms) => arms,
            other => panic!("expected Disjunction, got {other:?}"),
        };
        let err = resolve_search_filter_disjunction_sources(
            graph_id, &store, label_id, "d", &arms, &params,
        )
        .expect_err("missing rating index must fail before lookup");
        assert!(
            err.to_string()
                .contains("requires an active vertex property index"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn resolve_disjunction_sources_deduplicates_equality_and_merges_ranges() {
        let (store, admin, graph_id) = catalog_test_support::setup();
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern Document");
        for prop in ["category", "price", "rating"] {
            catalog_test_support::intern_property(&store, admin, catalog_test_support::GRAPH, prop);
        }
        for prop in ["category", "price", "rating"] {
            futures::executor::block_on(crate::index_catalog::create_test_property_index(
                graph_id,
                crate::index_ddl::IndexTarget {
                    kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                    label: "Document".into(),
                    property: prop.into(),
                    edge_direction: None,
                },
            ))
            .expect("create index");
        }

        let label_id = store
            .lookup_vertex_label_id(graph_id, "Document")
            .expect("lookup Document label");
        let params = BTreeMap::new();
        // Duplicate category=1, overlapping price ranges on the same property, and a separate
        // rating range so cross-property separation is observable.
        let filter = filter_or_expr(
            filter_eq_expr("category", Value::Int64(1)),
            filter_or_expr(
                filter_eq_expr("category", Value::Int64(1)),
                filter_or_expr(
                    filter_range_expr("price", leaph_gql::ast::CmpOp::Ge, Value::Int64(10)),
                    filter_or_expr(
                        filter_range_expr("price", leaph_gql::ast::CmpOp::Lt, Value::Int64(20)),
                        filter_range_expr("rating", leaph_gql::ast::CmpOp::Ge, Value::Int64(3)),
                    ),
                ),
            ),
        );
        let arms = match extract_search_filter("d", &filter).expect("filter shape") {
            SearchFilter::Disjunction(arms) => arms,
            other => panic!("expected Disjunction, got {other:?}"),
        };
        let sources = resolve_search_filter_disjunction_sources(
            graph_id, &store, label_id, "d", &arms, &params,
        )
        .expect("sources");

        assert_eq!(
            sources.len(),
            3,
            "expected one deduped equality and two range sources"
        );
        let equal_count = sources
            .iter()
            .filter(|s| matches!(s, CandidateUnionSource::Equal { .. }))
            .count();
        let range_count = sources
            .iter()
            .filter(|s| matches!(s, CandidateUnionSource::Range { .. }))
            .count();
        assert_eq!(
            equal_count, 1,
            "duplicate equality arm must collapse to one source"
        );
        assert_eq!(
            range_count, 2,
            "overlapping price ranges merge, rating stays separate"
        );
    }

    #[test]
    fn resolve_disjunction_sources_deterministic_order() {
        let (store, admin, graph_id) = catalog_test_support::setup();
        store
            .admin_intern_vertex_label(admin, catalog_test_support::GRAPH, "Document")
            .expect("intern Document");
        for prop in ["category", "price"] {
            catalog_test_support::intern_property(&store, admin, catalog_test_support::GRAPH, prop);
            futures::executor::block_on(crate::index_catalog::create_test_property_index(
                graph_id,
                crate::index_ddl::IndexTarget {
                    kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                    label: "Document".into(),
                    property: prop.into(),
                    edge_direction: None,
                },
            ))
            .expect("create index");
        }

        let label_id = store
            .lookup_vertex_label_id(graph_id, "Document")
            .expect("lookup Document label");
        let params = BTreeMap::new();
        let filter_ab = filter_or_expr(
            filter_eq_expr("category", Value::Int64(1)),
            filter_range_expr("price", leaph_gql::ast::CmpOp::Lt, Value::Int64(10)),
        );
        let filter_ba = filter_or_expr(
            filter_range_expr("price", leaph_gql::ast::CmpOp::Lt, Value::Int64(10)),
            filter_eq_expr("category", Value::Int64(1)),
        );
        let arms_ab = match extract_search_filter("d", &filter_ab).unwrap() {
            SearchFilter::Disjunction(arms) => arms,
            other => panic!("expected Disjunction, got {other:?}"),
        };
        let arms_ba = match extract_search_filter("d", &filter_ba).unwrap() {
            SearchFilter::Disjunction(arms) => arms,
            other => panic!("expected Disjunction, got {other:?}"),
        };
        let sources_ab = resolve_search_filter_disjunction_sources(
            graph_id, &store, label_id, "d", &arms_ab, &params,
        )
        .expect("sources ab");
        let sources_ba = resolve_search_filter_disjunction_sources(
            graph_id, &store, label_id, "d", &arms_ba, &params,
        )
        .expect("sources ba");
        assert_eq!(
            sources_ab, sources_ba,
            "source normalization must be order-independent"
        );
    }

    #[test]
    fn collect_disjunction_unions_mixed_equality_and_range_sources() {
        let eq_value = encode_filter_value(&Value::Int64(1)).expect("encode equality value");
        let equal_hit = PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 100,
        };
        let range_hit = PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 200,
        };
        let shared_hit = PostingHit {
            shard_id: ShardId::new(0),
            vertex_id: 300,
        };

        let client = MockDisjunctionClient::with_mixed_pages(
            std::collections::BTreeMap::from([(
                eq_value.clone(),
                vec![PostingHitPage {
                    hits: vec![equal_hit, shared_hit],
                    next: None,
                    done: true,
                }],
            )]),
            std::collections::BTreeMap::from([(
                (PropertyId::from_raw(7), vec![10u8], vec![20u8]),
                vec![PostingHitPage {
                    hits: vec![range_hit, shared_hit],
                    next: None,
                    done: true,
                }],
            )]),
        );

        let sources = vec![
            CandidateUnionSource::Equal {
                physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId::new(1)
                    .expect("physical id"),
                property_id: 5,
                value: eq_value,
            },
            CandidateUnionSource::Range {
                physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId::new(2)
                    .expect("physical id"),
                property_id: 7,
                low: vec![10u8],
                high: vec![20u8],
            },
        ];
        let result = pollster::block_on(collect_bounded_candidates_union_inner(
            vec![client],
            VertexLabelId::from_raw(1),
            sources,
        ))
        .expect("mixed union must succeed");

        let ids: Vec<u32> = result
            .into_iter()
            .map(|s| match s {
                VectorSubject::Vertex { vertex_id, .. } => vertex_id,
            })
            .collect();
        assert_eq!(ids.len(), 3);
        assert!(ids.contains(&100));
        assert!(ids.contains(&200));
        assert!(ids.contains(&300));
    }

    #[test]
    fn collect_disjunction_mixed_sources_resets_cursor_per_source() {
        let eq_value = encode_filter_value(&Value::Int64(1)).expect("encode equality value");
        let client = MockDisjunctionClient::with_mixed_pages(
            std::collections::BTreeMap::from([(
                eq_value.clone(),
                vec![PostingHitPage {
                    hits: vec![PostingHit {
                        shard_id: ShardId::new(0),
                        vertex_id: 100,
                    }],
                    next: None,
                    done: true,
                }],
            )]),
            std::collections::BTreeMap::from([(
                (PropertyId::from_raw(7), vec![10u8], vec![20u8]),
                vec![PostingHitPage {
                    hits: vec![PostingHit {
                        shard_id: ShardId::new(0),
                        vertex_id: 200,
                    }],
                    next: None,
                    done: true,
                }],
            )]),
        );

        let sources = vec![
            CandidateUnionSource::Equal {
                physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId::new(1)
                    .expect("physical id"),
                property_id: 5,
                value: eq_value,
            },
            CandidateUnionSource::Range {
                physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId::new(2)
                    .expect("physical id"),
                property_id: 7,
                low: vec![10u8],
                high: vec![20u8],
            },
        ];
        let calls = client.calls.clone();
        pollster::block_on(collect_bounded_candidates_union_inner(
            vec![client],
            VertexLabelId::from_raw(1),
            sources,
        ))
        .expect("mixed union");
        let cursors: Vec<Option<PropertyPostingCursor>> = calls
            .lock()
            .unwrap()
            .iter()
            .map(|(_, after)| after.clone())
            .collect();
        assert_eq!(cursors.len(), 2, "one call per source");
        assert!(
            cursors.iter().all(Option::is_none),
            "each source must start with a fresh cursor"
        );
    }

    // ── ADR 0156: SEARCH … EXPAND TO ───────────────────────────────────────────────

    fn shard_vertex(shard: u32, id: u32) -> VectorSubject {
        VectorSubject::Vertex {
            shard_id: ShardId::new(shard),
            vertex_id: id,
        }
    }

    fn weight(value: f64) -> ExpandWeight {
        ExpandWeight::new(value).unwrap()
    }

    #[test]
    fn expand_hits_scale_the_first_k_best_first_with_a_positive_floor() {
        let candidates = [
            SearchCandidate {
                subject: shard_vertex(0, 1),
                value: 0.1,
            },
            SearchCandidate {
                subject: shard_vertex(0, 2),
                value: 0.3,
            },
            SearchCandidate {
                subject: shard_vertex(1, 3),
                value: 0.5,
            },
        ];
        // A distance: the smallest is the best hit and scales to 1.
        let hits = expand_hits(&candidates, 2, true);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0], (shard_vertex(0, 1), 1.0));
        assert_eq!(hits[1], (shard_vertex(0, 2), EXPAND_HIT_FLOOR));
        // A score: the largest is the best.
        let hits = expand_hits(&candidates, 3, false);
        assert_eq!(hits[2], (shard_vertex(1, 3), 1.0));
        assert_eq!(hits[0], (shard_vertex(0, 1), EXPAND_HIT_FLOOR));
        // Equal scores all seed with full weight.
        let hits = expand_hits(&candidates[..1], 5, false);
        assert_eq!(hits, vec![(shard_vertex(0, 1), 1.0)]);
    }

    #[test]
    fn score_expanded_adds_weighted_pagerank_and_adjacency_and_keeps_the_limit() {
        let candidate = |id, hit_score, pagerank, adjacent| ExpandCandidate {
            local_vertex_id: id,
            hit_score,
            pagerank,
            adjacent,
        };
        let reached = [
            (ShardId::new(0), candidate(1, 1.0, 0.0, false)),
            (ShardId::new(0), candidate(2, 0.0, 0.4, true)),
            (ShardId::new(1), candidate(3, 0.0, 0.2, false)),
        ];
        let weights = ExpandWeights {
            pagerank: weight(1.0),
            adjacent: weight(0.3),
        };
        let scored = score_expanded(&reached, weights, 2);
        assert_eq!(scored.len(), 2);
        // 0 + 1·1 + 0.3 = 1.3 beats the hit's 1 + 0.
        assert_eq!(scored[0].subject, shard_vertex(0, 2));
        assert!((scored[0].value - 1.3).abs() < 1e-12);
        assert_eq!(scored[1].subject, shard_vertex(0, 1));
        // Without the walk's weights the hit leads.
        let hits_only = ExpandWeights {
            pagerank: weight(0.0),
            adjacent: weight(0.0),
        };
        let scored = score_expanded(&reached, hits_only, 3);
        assert_eq!(scored[0].subject, shard_vertex(0, 1));
        // Ties break by shard and id.
        assert_eq!(scored[1].subject, shard_vertex(0, 2));
        assert_eq!(scored[2].subject, shard_vertex(1, 3));
    }

    #[test]
    fn expand_weights_come_from_the_index_unless_the_query_overrides_them() {
        let index = ExpandWeights {
            pagerank: weight(0.2),
            adjacent: weight(0.5),
        };
        let record = Expr::new(ExprKind::RecordLiteral(vec![(
            "pagerank".into(),
            Expr::new(ExprKind::Literal(Value::Float64(5.0))),
        )]));
        let params = BTreeMap::new();
        let weights = resolve_expand_weights(&record, &params, index).unwrap();
        assert_eq!(weights.pagerank, weight(5.0));
        assert_eq!(weights.adjacent, weight(0.5));

        let params = BTreeMap::from([(
            "w".to_string(),
            Value::Record(vec![("adjacent".into(), Value::Int64(1))]),
        )]);
        let weights = resolve_expand_weights(&param_expr("w"), &params, index).unwrap();
        assert_eq!(weights.pagerank, weight(0.2));
        assert_eq!(weights.adjacent, weight(1.0));

        let bad = BTreeMap::from([(
            "w".to_string(),
            Value::Record(vec![("gamma".into(), Value::Float64(1.0))]),
        )]);
        assert!(resolve_expand_weights(&param_expr("w"), &bad, index).is_err());
        let negative = BTreeMap::from([(
            "w".to_string(),
            Value::Record(vec![("pagerank".into(), Value::Float64(-1.0))]),
        )]);
        assert!(resolve_expand_weights(&param_expr("w"), &negative, index).is_err());
    }

    #[test]
    fn expand_limit_is_bounded_by_what_a_shard_returns() {
        let shape = |limit| ExpandShape {
            binding: "p".into(),
            label_id: VertexLabelId::from_raw(1),
            hops: Some(ExpandHops::Two),
            limit_expr: Expr::int(limit),
            weights_expr: None,
        };
        let params = BTreeMap::new();
        let resolved = resolve_expand(&shape(50), &params, ExpandWeights::default()).unwrap();
        assert_eq!(resolved.limit, 50);
        assert_eq!(resolved.weights, ExpandWeights::default());
        assert!(resolve_expand(&shape(1_001), &params, ExpandWeights::default()).is_err());
        assert!(resolve_expand(&shape(0), &params, ExpandWeights::default()).is_err());
    }

    #[test]
    fn rerank_mixes_the_scaled_search_score_with_the_scaled_maxsim() {
        let window = [
            (shard_vertex(0, 1), 0.9),
            (shard_vertex(0, 2), 0.5),
            (shard_vertex(0, 3), 0.1),
        ];
        // MaxSim prefers the last hit; at weight 0 the search order stays.
        let late = [Some(2.0), Some(4.0), Some(6.0)];
        let kept = mix_rerank(&window, &late, 0.0);
        let order: Vec<_> = kept.iter().map(|c| c.key).collect();
        assert_eq!(
            order,
            vec![shard_vertex(0, 1), shard_vertex(0, 2), shard_vertex(0, 3)]
        );
        // At 0.75: hit 3 = 0.75, hit 2 = 0.125 + 0.375 = 0.5, hit 1 = 0.25.
        let mixed = mix_rerank(&window, &late, 0.75);
        assert_eq!(mixed[0].key, shard_vertex(0, 3));
        assert!((mixed[0].score - 0.75).abs() < 1e-12);
        assert_eq!(mixed[1].key, shard_vertex(0, 2));
        assert!((mixed[1].score - 0.5).abs() < 1e-12);
        assert_eq!(mixed[2].key, shard_vertex(0, 1));
        // Equal mixed scores keep the search's order.
        let tied = mix_rerank(&window[..2], &[Some(1.0), Some(3.0)], 0.5);
        assert_eq!(tied[0].key, shard_vertex(0, 1));
        assert_eq!(tied[1].key, shard_vertex(0, 2));
    }

    #[test]
    fn a_hit_without_token_vectors_takes_the_lowest_maxsim() {
        let window = [(shard_vertex(0, 1), 1.0), (shard_vertex(0, 2), 0.0)];
        let mixed = mix_rerank(&window, &[None, Some(5.0)], 0.5);
        // Every present MaxSim is equal, so all scale to 1, and the missing one takes it too.
        assert_eq!(mixed[0].key, shard_vertex(0, 1));
        assert!((mixed[0].score - 1.0).abs() < 1e-12);
        let mixed = mix_rerank(&window, &[None, None], 1.0);
        assert!(mixed.iter().all(|c| c.score == 0.0));
    }

    #[test]
    fn rerank_needs_token_vectors_its_source_a_text_and_a_weight_in_range() {
        use gleaph_graph_kernel::vector_index::LateFormat;
        let index = |late: Option<LateFormat>, source: Option<&str>| {
            vector_index_catalog::VectorIndexDefRecord {
                index_id: 1,
                index_name_id: gleaph_graph_kernel::entry::IndexNameId::from_raw(1),
                embedding_name_id: gleaph_graph_kernel::entry::EmbeddingNameId::from_raw(1),
                labels: vec![gleaph_graph_kernel::entry::VertexLabelId::from_raw(1)],
                kind: VectorIndexKind::IvfFlat,
                metric: VectorMetric::Cosine,
                encoding: VectorEncoding::I8,
                dims: 384,
                model: Some(EmbeddingModelId::BekkoEmbeddingV1A8m),
                model_image: None,
                search_weights: gleaph_graph_kernel::search_weights::SearchWeights::default(),
                tuned: None,
                late,
                source: source.map(str::to_string),
                target: None,
                activation_state: vector_index_catalog::VectorIndexActivationState::Registered,
                lifecycle: vector_index_catalog::VectorIndexLifecycle::Active,
            }
        };
        let def = index(Some(LateFormat::Residual2Dims64Cap128), Some("body"));
        let shape = |property: &str, weight: Option<Expr>| RerankShape {
            query_expr: param_expr("q"),
            property: property.into(),
            weight_expr: weight,
        };
        let params = BTreeMap::from([("q".to_string(), Value::Text("kobe port".into()))]);
        let resolved = resolve_rerank(&shape("body", None), &params, &def, 50).unwrap();
        assert_eq!(
            resolved,
            ResolvedRerank {
                query: RerankQuery::Text("kobe port".into()),
                weight: 0.5,
                passages: 2,
            }
        );
        let weighted = shape(
            "body",
            Some(Expr::new(ExprKind::Literal(Value::Float64(0.3)))),
        );
        assert_eq!(
            resolve_rerank(&weighted, &params, &def, 50).unwrap().weight,
            0.3
        );
        assert!(resolve_rerank(&shape("body", None), &params, &index(None, None), 50).is_err());
        let wrong = resolve_rerank(&shape("title", None), &params, &def, 50).unwrap_err();
        assert!(
            wrong
                .to_string()
                .contains("source property body, not title"),
            "{wrong}"
        );
        let unnamed = index(Some(LateFormat::Residual2Dims64Cap128), None);
        assert!(resolve_rerank(&shape("body", None), &params, &unnamed, 50).is_err());
        let too_heavy = shape(
            "body",
            Some(Expr::new(ExprKind::Literal(Value::Float64(1.5)))),
        );
        assert!(resolve_rerank(&too_heavy, &params, &def, 50).is_err());
        let vector = BTreeMap::from([("q".to_string(), Value::Int64(1))]);
        assert!(resolve_rerank(&shape("body", None), &vector, &def, 50).is_err());
        let max_hits = MAX_RERANK_PASSAGES / 2;
        assert!(resolve_rerank(&shape("body", None), &params, &def, max_hits).is_ok());
        assert!(resolve_rerank(&shape("body", None), &params, &def, max_hits + 1).is_err());
        // The index's weight and passages replace the engine defaults; a query WEIGHT still wins.
        let mut tuned = def.clone();
        tuned.search_weights = tuned.search_weights.patched(&SearchWeightsPatch {
            rerank_weight: RerankWeight::new(0.7),
            rerank_passages: RerankPassages::new(4),
            ..SearchWeightsPatch::default()
        });
        let resolved = resolve_rerank(&shape("body", None), &params, &tuned, 100).unwrap();
        assert_eq!((resolved.weight, resolved.passages), (0.7, 4));
        assert!(resolve_rerank(&shape("body", None), &params, &tuned, 101).is_err());
        assert_eq!(
            resolve_rerank(&weighted, &params, &tuned, 50)
                .unwrap()
                .weight,
            0.3
        );
    }
}
