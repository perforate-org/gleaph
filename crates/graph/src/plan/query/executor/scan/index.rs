use std::collections::BTreeMap;

use gleaph_graph_kernel::index::{
    IndexEqualSpec, IndexIntersectionRequest, LookupRangePageRequest, MAX_INDEX_VALUE_KEY_BYTES,
    PostingRangeRequest, validate_index_value_key_bytes,
};
use leaph_gql::ValueIndexKeyError;
use leaph_gql::ast::CmpOp;
use leaph_gql::{Value, value_to_index_key_bytes};
use leaph_gql_planner::plan::{ConditionalScanCandidate, IndexScanSpec, KeyOrder, ScanValue, Str};

use crate::facade::GraphStore;
use crate::federation::FederationPort;
use crate::gql_execution_context::GqlExecutionContext;
use crate::index::lookup::PropertyIndexLookup;
use crate::plan::query::error::PlanQueryError;
use crate::plan::query::executor::context::ExecuteCtx;
use crate::plan::query::row::PlanRow;
use gleaph_graph_kernel::index::PostingHit;

fn property_id_for_scan(
    execution: &GqlExecutionContext,
    property_name: &str,
) -> Result<u32, PlanQueryError> {
    execution
        .resolved_property_id(property_name)
        .map(gleaph_graph_kernel::entry::PropertyId::raw)
        .ok_or_else(|| PlanQueryError::MissingResolvedProperty {
            name: property_name.to_owned(),
        })
}

/// Resolve the scan literal/parameter to its [`Value`].
pub(crate) fn resolve_scan_bound_value(
    sv: &ScanValue,
    parameters: &BTreeMap<String, Value>,
) -> Result<Value, PlanQueryError> {
    match sv {
        ScanValue::Literal(val) => Ok(val.clone()),
        ScanValue::Parameter(name) => parameters
            .get(crate::plan::query::param_map_key(name.as_ref()))
            .cloned()
            .ok_or_else(|| PlanQueryError::MissingParameter {
                name: name.to_string(),
            }),
        // IN lists are expanded into per-element probes before resolution.
        ScanValue::InList(_) => Err(PlanQueryError::UnsupportedOp(
            "IndexScan(unexpanded IN-list scan value)",
        )),
        // Prefix bounds are lowered into a Between interval by the dedicated
        // text-prefix path before the pattern itself would be resolved.
        ScanValue::TextPrefix(_) => Err(PlanQueryError::UnsupportedOp(
            "IndexScan(unlowered text-prefix scan value)",
        )),
    }
}

fn validated_index_payload_bytes(value: &Value) -> Result<Option<Vec<u8>>, PlanQueryError> {
    value_to_index_key_bytes(value)
        .map_err(|_| PlanQueryError::InvalidExpressionValue {
            expression: "index scan value encoding".to_owned(),
        })
        .and_then(|bytes| {
            let Some(bytes) = bytes else {
                return Ok(None);
            };
            validate_index_value_key_bytes(&bytes).map_err(|_| {
                PlanQueryError::InvalidExpressionValue {
                    expression: "index value key exceeds maximum encoded size".to_owned(),
                }
            })?;
            Ok(Some(bytes))
        })
}

pub(crate) fn resolve_scan_payload_bytes(
    sv: &ScanValue,
    parameters: &BTreeMap<String, Value>,
) -> Result<Option<Vec<u8>>, PlanQueryError> {
    let v = resolve_scan_bound_value(sv, parameters)?;
    validated_index_payload_bytes(&v)
}

/// Equality probe payloads for an edge-index bound: one independently resolved
/// payload per IN-list element, or the single payload of a literal/parameter
/// bound. `None` payloads are Null bounds that can never satisfy equality; a
/// missing parameter fails closed instead of narrowing the union silently.
pub(crate) fn resolve_edge_equality_probe_payloads(
    sv: &ScanValue,
    parameters: &BTreeMap<String, Value>,
) -> Result<Vec<Option<Vec<u8>>>, PlanQueryError> {
    match sv {
        ScanValue::InList(elements) => elements
            .iter()
            .map(|element| resolve_scan_payload_bytes(element, parameters))
            .collect(),
        single => Ok(vec![resolve_scan_payload_bytes(single, parameters)?]),
    }
}

/// What one vertex property index probe found.
enum ProbeHits {
    /// The postings the index holds for the probe, each vertex once.
    Hits(Vec<PostingHit>),
    /// The comparison domain has no index interval: the residual filter must decide over a node
    /// scan instead.
    NotPushedDown,
}

pub(crate) async fn execute_index_scan(
    ctx: &ExecuteCtx<'_>,
    rows: Vec<PlanRow>,
    variable: &str,
    property_name: &str,
    scan_value: &ScanValue,
    cmp: CmpOp,
    order: KeyOrder,
) -> Result<Vec<PlanRow>, PlanQueryError> {
    let Some(ix) = ctx.index else {
        return Err(PlanQueryError::UnsupportedOp("IndexScan(no index client)"));
    };
    match vertex_index_probe(ctx, ix, property_name, scan_value, cmp).await? {
        ProbeHits::Hits(mut hits) => {
            // The index answers in ascending key order; a scan the planner asked to deliver
            // descending rows hands them over from the largest key down.
            if order == KeyOrder::Descending {
                hits.reverse();
            }
            Ok(ctx
                .federation
                .bind_index_hits(ctx.store, &rows, variable, &hits))
        }
        ProbeHits::NotPushedDown => node_scan_for_residual(ctx, rows, variable),
    }
}

/// `PlanOp::IndexUnion`: the vertices any arm finds, each bound once.
///
/// The union's `OR` stays in the residual filter, so an arm whose domain has no index interval
/// turns the whole union into a node scan rather than dropping that arm's rows.
pub(crate) async fn execute_index_union(
    ctx: &ExecuteCtx<'_>,
    rows: Vec<PlanRow>,
    variable: &str,
    arms: &[IndexScanSpec],
) -> Result<Vec<PlanRow>, PlanQueryError> {
    let Some(ix) = ctx.index else {
        return Err(PlanQueryError::UnsupportedOp("IndexUnion(no index client)"));
    };
    let mut seen = std::collections::BTreeSet::<(u32, u32)>::new();
    let mut merged = Vec::new();
    for arm in arms {
        match vertex_index_probe(ctx, ix, arm.property.as_ref(), &arm.value, arm.cmp).await? {
            ProbeHits::Hits(hits) => merged.extend(
                hits.into_iter()
                    .filter(|hit| seen.insert((hit.shard_id.raw(), hit.vertex_id))),
            ),
            ProbeHits::NotPushedDown => return node_scan_for_residual(ctx, rows, variable),
        }
    }
    Ok(ctx
        .federation
        .bind_index_hits(ctx.store, &rows, variable, &merged))
}

/// Whether one of `arms` finds `vertex` in its index, by the same key test the index answers the
/// arm with: the vertex's encoded property value equals an equality bound or lies in a range or
/// prefix interval. A page of a later arm's walk skips such a vertex, since that arm's walk read
/// it.
pub(crate) fn union_arms_cover(
    store: &GraphStore,
    execution: &GqlExecutionContext,
    parameters: &BTreeMap<String, Value>,
    vertex: gleaph_graph_kernel::entry::VertexId,
    arms: &[IndexScanSpec],
) -> Result<bool, PlanQueryError> {
    for arm in arms {
        let pid = property_id_for_scan(execution, arm.property.as_ref())?;
        let Some(value) = store.vertex_property(
            vertex,
            gleaph_graph_kernel::entry::PropertyId::from_raw(pid),
        ) else {
            continue;
        };
        let Ok(Some(key)) = value_to_index_key_bytes(&value) else {
            continue;
        };
        let covered = match (&arm.value, arm.cmp) {
            (ScanValue::TextPrefix(pattern), CmpOp::Eq) => {
                let pattern = resolve_scan_bound_value(pattern, parameters)?;
                leaph_gql::value_index_key::text_prefix_range_bounds(&pattern)
                    .is_ok_and(|(low, high)| low <= key && key < high)
            }
            (ScanValue::InList(elements), CmpOp::Eq) => {
                let mut any = false;
                for element in elements {
                    any |= resolve_scan_payload_bytes(element, parameters)?.as_ref() == Some(&key);
                }
                any
            }
            (single, CmpOp::Eq) => {
                resolve_scan_payload_bytes(single, parameters)?.as_ref() == Some(&key)
            }
            (bound, cmp) => {
                let bound = resolve_scan_bound_value(bound, parameters)?;
                leaph_gql::value_index_key::range_bounds(&bound, cmp)
                    .is_ok_and(|(low, high)| low <= key && key < high)
            }
        };
        if covered {
            return Ok(true);
        }
    }
    Ok(false)
}

fn node_scan_for_residual(
    ctx: &ExecuteCtx<'_>,
    rows: Vec<PlanRow>,
    variable: &str,
) -> Result<Vec<PlanRow>, PlanQueryError> {
    let variable_str = Str::from(variable);
    execute_node_scan(ctx.store, rows, (&variable_str, None), &ctx.execution, None)
}

/// Probe one vertex property index the way `PlanOp::IndexScan` describes: an equality, an IN-list
/// union of equalities, a one-sided range or a text prefix.
async fn vertex_index_probe(
    ctx: &ExecuteCtx<'_>,
    ix: &dyn PropertyIndexLookup,
    property_name: &str,
    scan_value: &ScanValue,
    cmp: CmpOp,
) -> Result<ProbeHits, PlanQueryError> {
    let pid = property_id_for_scan(&ctx.execution, property_name)?;
    // A text-prefix anchor lowers into one Between interval over the encoded
    // TEXT domain; it shares the one-sided range path's size validation, empty
    // handling, and unsupported-domain node-scan fallback.
    if let ScanValue::TextPrefix(pattern) = scan_value {
        if cmp != CmpOp::Eq {
            return Err(PlanQueryError::UnsupportedOp(
                "IndexScan(text-prefix scan with non-equality comparison)",
            ));
        }
        let pattern_value = resolve_scan_bound_value(pattern, ctx.parameters)?;
        return text_prefix_probe(ix, pid, pattern_value).await;
    }
    // An IN-list anchor unions one equality probe per element; every other scan
    // value probes exactly one bound. Elements resolve independently so a
    // missing parameter fails closed instead of narrowing the union silently.
    let probe_values: Vec<Value> = match scan_value {
        ScanValue::InList(elements) => {
            if cmp != CmpOp::Eq {
                return Err(PlanQueryError::UnsupportedOp(
                    "IndexScan(IN list with non-equality comparison)",
                ));
            }
            let mut resolved = Vec::with_capacity(elements.len());
            for element in elements {
                resolved.push(resolve_scan_bound_value(element, ctx.parameters)?);
            }
            resolved
        }
        single => vec![resolve_scan_bound_value(single, ctx.parameters)?],
    };
    let mut probe_keys = Vec::with_capacity(probe_values.len());
    for value in &probe_values {
        probe_keys.push(validated_index_payload_bytes(value)?);
    }
    let physical_index_id = crate::index::catalog_context::unique_active_vertex_physical_index_id(
        gleaph_graph_kernel::entry::PropertyId::from_raw(pid),
    )
    .ok_or(PlanQueryError::UnsupportedOp(
        "IndexScan(no unique physical index namespace)",
    ))?;

    if cmp == CmpOp::Eq {
        let hits = if probe_keys.len() > 1 {
            // Union of point probes, deduplicated on (shard, vertex): a vertex
            // whose property equals two list elements must bind exactly one row.
            // Blocks are concatenated in encoded payload byte order:
            // encoded byte order equals domain order by construction, so an
            // ordered-delivery consumer sees globally ascending keys. Null bounds
            // contribute no block because no posting can equal them.
            let mut ordered_blocks: Vec<&Vec<u8>> = probe_keys.iter().flatten().collect();
            ordered_blocks.sort_unstable();
            ordered_blocks.dedup();
            let mut seen = std::collections::BTreeSet::<(u32, u32)>::new();
            let mut merged = Vec::new();
            for bytes in ordered_blocks {
                for hit in ix
                    .lookup_equal(physical_index_id, pid, bytes.clone())
                    .await?
                {
                    if seen.insert((hit.shard_id.raw(), hit.vertex_id)) {
                        merged.push(hit);
                    }
                }
            }
            merged
        } else {
            let Some(bytes) = probe_keys.into_iter().flatten().next() else {
                // A Null bound (or an empty IN list) can never satisfy equality.
                return Ok(ProbeHits::Hits(Vec::new()));
            };
            ix.lookup_equal(physical_index_id, pid, bytes).await?
        };
        return Ok(ProbeHits::Hits(hits));
    }

    // One-sided range bound. Only reachable with a single scan value.
    let value = probe_values
        .into_iter()
        .next()
        .ok_or_else(|| PlanQueryError::UnsupportedOp("IndexScan(range without bound)"))?;
    match range_interval(&value, cmp)? {
        RangeInterval::Between(range) => Ok(ProbeHits::Hits(
            ix.lookup_range(physical_index_id, pid, &range).await?,
        )),
        RangeInterval::Empty => Ok(ProbeHits::Hits(Vec::new())),
        RangeInterval::NotPushedDown => Ok(ProbeHits::NotPushedDown),
    }
}

/// The index interval of a one-sided range bound.
enum RangeInterval {
    Between(PostingRangeRequest),
    /// The domain-clamped interval is empty: no posting can satisfy the comparison.
    Empty,
    /// Unsupported comparison domain (Bool/List/Record/Path/Extension/Duration): the plan's
    /// residual filter enforces the predicate over a node scan.
    NotPushedDown,
}

fn range_interval(value: &Value, cmp: CmpOp) -> Result<RangeInterval, PlanQueryError> {
    match leaph_gql::value_index_key::range_bounds(value, cmp) {
        Ok((low, high)) if low < high => {
            for bound in [&low, &high] {
                if bound.len() > MAX_INDEX_VALUE_KEY_BYTES {
                    return Err(PlanQueryError::InvalidExpressionValue {
                        expression: "index range bound exceeds maximum encoded size".to_owned(),
                    });
                }
            }
            Ok(RangeInterval::Between(PostingRangeRequest::Between {
                low,
                high,
            }))
        }
        Ok(_) => Ok(RangeInterval::Empty),
        Err(ValueIndexKeyError::UnsupportedRangeDomain) => Ok(RangeInterval::NotPushedDown),
        Err(err) => Err(PlanQueryError::InvalidExpressionValue {
            expression: format!("index scan range bound: {err}"),
        }),
    }
}

/// What a leading index scan reads when a `TopK` takes its rows in the scan's key order.
pub(crate) enum OrderedRange {
    /// The first page of the scan's one-sided range; later pages resume past its cursor.
    Pages(LookupRangePageRequest),
    /// No posting can satisfy the scan's bound.
    Empty,
    /// Not one range the index can page (an equality, an IN list, a prefix, a domain the index
    /// cannot order): the scan reads everything as usual.
    Whole,
}

/// The index range `IndexScan { property, value, cmp }` pages through, first `limit` hits at a
/// time.
pub(crate) fn ordered_range(
    ctx: &ExecuteCtx<'_>,
    property_name: &str,
    scan_value: &ScanValue,
    cmp: CmpOp,
    limit: u32,
) -> Result<OrderedRange, PlanQueryError> {
    if cmp == CmpOp::Eq || matches!(scan_value, ScanValue::InList(_) | ScanValue::TextPrefix(_)) {
        return Ok(OrderedRange::Whole);
    }
    let pid = property_id_for_scan(&ctx.execution, property_name)?;
    let value = resolve_scan_bound_value(scan_value, ctx.parameters)?;
    let range = match range_interval(&value, cmp)? {
        RangeInterval::Between(range) => range,
        RangeInterval::Empty => return Ok(OrderedRange::Empty),
        RangeInterval::NotPushedDown => return Ok(OrderedRange::Whole),
    };
    let Some(physical_index_id) =
        crate::index::catalog_context::unique_active_vertex_physical_index_id(
            gleaph_graph_kernel::entry::PropertyId::from_raw(pid),
        )
    else {
        return Ok(OrderedRange::Whole);
    };
    Ok(OrderedRange::Pages(LookupRangePageRequest {
        physical_index_id,
        property_id: pid,
        range,
        after: None,
        limit,
    }))
}

async fn text_prefix_probe(
    ix: &dyn PropertyIndexLookup,
    pid: u32,
    pattern: Value,
) -> Result<ProbeHits, PlanQueryError> {
    match leaph_gql::value_index_key::text_prefix_range_bounds(&pattern) {
        Ok((low, high)) => {
            for bound in [&low, &high] {
                if bound.len() > MAX_INDEX_VALUE_KEY_BYTES {
                    return Err(PlanQueryError::InvalidExpressionValue {
                        expression: "index range bound exceeds maximum encoded size".to_owned(),
                    });
                }
            }
            let physical_index_id =
                crate::index::catalog_context::unique_active_vertex_physical_index_id(
                    gleaph_graph_kernel::entry::PropertyId::from_raw(pid),
                )
                .ok_or(PlanQueryError::UnsupportedOp(
                    "IndexScan(no unique physical index namespace)",
                ))?;
            let raw_hits = ix
                .lookup_range(
                    physical_index_id,
                    pid,
                    &PostingRangeRequest::Between { low, high },
                )
                .await?;
            // Deduplicate on (shard, vertex), mirroring the IN-list union: one
            // vertex must bind exactly one row regardless of posting layout.
            let mut seen = std::collections::BTreeSet::<(u32, u32)>::new();
            Ok(ProbeHits::Hits(
                raw_hits
                    .into_iter()
                    .filter(|hit| seen.insert((hit.shard_id.raw(), hit.vertex_id)))
                    .collect(),
            ))
        }
        // A Null pattern can never satisfy STARTS WITH under three-valued
        // logic, so the scan binds no rows.
        Err(ValueIndexKeyError::UnsupportedValue) if pattern == Value::Null => {
            Ok(ProbeHits::Hits(Vec::new()))
        }
        // A non-TEXT resolved pattern cannot form a TEXT prefix interval: do not
        // push down; the plan's residual filter enforces the predicate over the
        // node scan.
        Err(ValueIndexKeyError::UnsupportedRangeDomain) => Ok(ProbeHits::NotPushedDown),
        Err(err) => Err(PlanQueryError::InvalidExpressionValue {
            expression: format!("index scan prefix bound: {err}"),
        }),
    }
}

pub(crate) async fn execute_conditional_index_scan(
    ctx: &ExecuteCtx<'_>,
    rows: Vec<PlanRow>,
    candidates: &[ConditionalScanCandidate],
    fallback_label: Option<&str>,
    fallback_variable: &Str,
) -> Result<Vec<PlanRow>, PlanQueryError> {
    for c in candidates {
        let pv = ctx
            .parameters
            .get(c.param_name.as_ref())
            .cloned()
            .unwrap_or(Value::Null);
        if pv != Value::Null {
            // One-sided ranges push down only their domain-clamped interval; anything else
            // (unsupported comparison domain, unencodable or oversized value, empty clamped
            // interval) takes the non-index filter path via the labeled node-scan fallback.
            let range_request = if c.cmp == CmpOp::Eq {
                None
            } else {
                match leaph_gql::value_index_key::range_bounds(&pv, c.cmp) {
                    Ok((low, high))
                        if low < high
                            && low.len() <= MAX_INDEX_VALUE_KEY_BYTES
                            && high.len() <= MAX_INDEX_VALUE_KEY_BYTES =>
                    {
                        Some(PostingRangeRequest::Between { low, high })
                    }
                    _ => break,
                }
            };
            let Some(bytes) = value_to_index_key_bytes(&pv).ok().flatten() else {
                break;
            };
            if validate_index_value_key_bytes(&bytes).is_err() {
                break;
            }
            let Some(ix) = ctx.index else {
                return Err(PlanQueryError::UnsupportedOp(
                    "ConditionalIndexScan(no index client)",
                ));
            };
            let pid = property_id_for_scan(&ctx.execution, c.property.as_ref())?;
            let physical_index_id =
                crate::index::catalog_context::unique_active_vertex_physical_index_id(
                    gleaph_graph_kernel::entry::PropertyId::from_raw(pid),
                )
                .ok_or(PlanQueryError::UnsupportedOp(
                    "ConditionalIndexScan(no unique physical index namespace)",
                ))?;
            let hits = match range_request {
                Some(req) => ix.lookup_range(physical_index_id, pid, &req).await?,
                None => ix.lookup_equal(physical_index_id, pid, bytes).await?,
            };
            return Ok(ctx.federation.bind_index_hits(
                ctx.store,
                &rows,
                c.variable.as_ref(),
                &hits,
            ));
        }
    }
    execute_node_scan(
        ctx.store,
        rows,
        (fallback_variable, fallback_label),
        &ctx.execution,
        None,
    )
}

pub(crate) async fn execute_index_intersection(
    ctx: &ExecuteCtx<'_>,
    rows: Vec<PlanRow>,
    variable: &str,
    scans: &[IndexScanSpec],
) -> Result<Vec<PlanRow>, PlanQueryError> {
    let Some(ix) = ctx.index else {
        return Err(PlanQueryError::UnsupportedOp(
            "IndexIntersection(no index client)",
        ));
    };
    let mut specs = Vec::with_capacity(scans.len());
    for spec in scans {
        if spec.cmp != CmpOp::Eq {
            return Err(PlanQueryError::UnsupportedOp("IndexIntersection.cmp"));
        }
        let pid = property_id_for_scan(&ctx.execution, spec.property.as_ref())?;
        let Some(bytes) = resolve_scan_payload_bytes(&spec.value, ctx.parameters)? else {
            return Ok(Vec::new());
        };
        let physical_index_id =
            crate::index::catalog_context::unique_active_vertex_physical_index_id(
                gleaph_graph_kernel::entry::PropertyId::from_raw(pid),
            )
            .ok_or(PlanQueryError::UnsupportedOp(
                "IndexIntersection(no unique physical index namespace)",
            ))?;
        specs.push(IndexEqualSpec::vertex(physical_index_id, pid, bytes));
    }
    if specs.len() < 2 {
        return Ok(Vec::new());
    }
    let result = ix
        .lookup_intersection(&IndexIntersectionRequest { specs })
        .await?;
    let gleaph_graph_kernel::index::IndexIntersectionResult::Vertices(hits) = result else {
        return Err(PlanQueryError::UnsupportedOp(
            "IndexIntersection(edge result for a vertex scan)",
        ));
    };
    Ok(ctx
        .federation
        .bind_index_hits(ctx.store, &rows, variable, &hits))
}

/// The property filter right after a node scan, which a vertex column may narrow the scan by.
pub(crate) struct ScanFilter<'a> {
    pub(crate) predicates: &'a [leaph_gql::ast::Expr],
    pub(crate) parameters: &'a BTreeMap<String, Value>,
}

pub(crate) fn execute_node_scan(
    store: &GraphStore,
    rows: Vec<PlanRow>,
    (variable, label): (&Str, Option<&str>),
    execution: &GqlExecutionContext,
    filter: Option<ScanFilter<'_>>,
) -> Result<Vec<PlanRow>, PlanQueryError> {
    use crate::plan::query::executor::PlanBinding;

    let label_id = match label {
        Some(label) => execution
            .resolved_vertex_label_id(label)
            .map(Some)
            .ok_or_else(|| PlanQueryError::MissingResolvedLabel {
                namespace: "node",
                name: label.to_owned(),
            })?,
        None => None,
    };
    let narrowed = match filter {
        Some(filter) if rows.iter().any(|row| row.get(variable).is_none()) => {
            super::column::column_candidates(
                store,
                variable,
                filter.predicates,
                filter.parameters,
                execution,
            )?
        }
        _ => None,
    };

    let mut out = Vec::new();
    for row in rows {
        for vertex_id in super::node_scan_vertices(
            store,
            &row,
            variable,
            label_id,
            narrowed.as_deref(),
            gleaph_graph_kernel::entry::VertexId::default(),
        ) {
            out.extend(row.bind([(variable.as_ref(), PlanBinding::Vertex(vertex_id).into())]));
        }
    }
    Ok(out)
}
