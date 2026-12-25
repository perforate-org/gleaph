//! Index anchor detection and per-shard seed binding for graph dispatch.
//!
//! The router resolves query entry points via graph-index before calling graph shards.
//! [`IndexAnchor`] captures the leading anchor op (`IndexScan`, `IndexIntersection`, or
//! labeled `NodeScan`); hits are encoded into `seed_bindings_blob` so shards can skip
//! that op.

use std::collections::{BTreeMap, BTreeSet};

use gleaph_graph_kernel::entry::{GraphId, PropertyId};
use gleaph_graph_kernel::federation::ShardId;
use gleaph_graph_kernel::index::{
    EdgePostingHit, IndexEqualSpec, PhysicalIndexId, PostingHit, validate_index_value_key_bytes,
};
use gleaph_graph_kernel::plan_exec::{
    LocalEdgePosting, SeedBindingEntry, SeedBindingsWire, SeedRelationWire,
};
use leaph_gql::Value;
use leaph_gql::ast::{CmpOp, Expr, ExprKind};
use leaph_gql::types::{EdgeDirection, LabelExpr};
use leaph_gql::value_to_index_key_bytes;
use leaph_gql_planner::GraphStats;
use leaph_gql_planner::PhysicalPlan;
use leaph_gql_planner::plan::{IndexScanSpec, PlanOp, ScanValue, Str};

use crate::edge_index_direction::wire_labels_for_query;
use crate::facade::stable::indexed_catalog;
use crate::facade::store::RouterStore;
use crate::planner_stats::RouterGraphStats;
use crate::state::RouterError;

/// Index lookup anchor extracted from a physical plan.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum IndexAnchor {
    /// Single equality `IndexScan` (`lookup_equal`).
    Equal(SeedProbe),
    /// Union of equality `IndexScan` point probes over one property
    /// (`WHERE v.prop IN (…)` anchor; per-probe `lookup_equal`, merged with
    /// global deduplication).
    EqualUnion {
        variable: String,
        probes: Vec<SeedProbe>,
    },
    /// Leading `EdgeIndexScan` (`lookup_edge_equal`).
    EdgeEqual(EdgeSeedProbe),
    /// Union of equality `EdgeIndexScan` point probes over one property
    /// (`WHERE e.prop IN (…)` anchor; per-probe `lookup_edge_equal`, merged
    /// with global edge-identity deduplication).
    EdgeEqualUnion {
        variable: String,
        probes: Vec<EdgeSeedProbe>,
    },
    /// Single range `IndexScan` bound (`lookup_range`, one-sided only).
    Range(RangeSeedProbe),
    /// Text prefix `IndexScan` bound (`lookup_range`, encoded TEXT prefix interval).
    Prefix(PrefixSeedProbe),
    /// Leading one-sided range `EdgeIndexScan` (`lookup_edge_range`, domain-clamped at execution).
    EdgeRange(EdgeRangeSeedProbe),
    /// Text prefix `EdgeIndexScan` bound (`lookup_edge_range`, encoded TEXT prefix interval).
    EdgePrefix(EdgePrefixSeedProbe),
    /// Multiple equality arms (`lookup_intersection`).
    Intersection {
        variable: String,
        specs: Vec<IndexEqualSpec>,
    },
    /// `IndexUnion`: one vertex anchor per `OR` arm (each an `Equal`, `EqualUnion`, `Range` or
    /// `Prefix` anchor of the same variable), merged with global deduplication.
    Union {
        variable: String,
        arms: Vec<IndexAnchor>,
    },
    /// Labeled `NodeScan` (paginated `lookup_label_page` per shard).
    Label {
        variable: String,
        vertex_label_id: u32,
    },
    /// Multi-label `NodeScan` + `IsLabeled` filters (paginated walk + label sieve).
    LabelIntersection {
        variable: String,
        vertex_label_ids: Vec<u32>,
    },
}

impl IndexAnchor {
    /// Variable bound by this anchor (also used in `SeedBindingsWire`).
    pub fn variable(&self) -> &str {
        match self {
            Self::Equal(probe) => probe.variable.as_str(),
            Self::EqualUnion { variable, .. } => variable.as_str(),
            Self::EdgeEqual(probe) => probe.variable.as_str(),
            Self::EdgeEqualUnion { variable, .. } => variable.as_str(),
            Self::Range(probe) => probe.variable.as_str(),
            Self::Prefix(probe) => probe.variable.as_str(),
            Self::EdgeRange(probe) => probe.variable.as_str(),
            Self::EdgePrefix(probe) => probe.variable.as_str(),
            Self::Intersection { variable, .. } | Self::Union { variable, .. } => variable.as_str(),
            Self::Label { variable, .. } => variable.as_str(),
            Self::LabelIntersection { variable, .. } => variable.as_str(),
        }
    }

    /// Scan physical plans for the first index anchor (`IndexIntersection`, equality `IndexScan`, or labeled `NodeScan`).
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "convenience wrapper over SeedAnchorSet::from_plans"
        )
    )]
    pub fn from_plans(
        plans: &[PhysicalPlan],
        parameters: &BTreeMap<String, Value>,
        store: &RouterStore,
        graph_id: GraphId,
    ) -> Result<Option<Self>, RouterError> {
        let stats = RouterGraphStats::from_catalog(
            graph_id,
            BTreeSet::new(),
            BTreeSet::new(),
            BTreeSet::new(),
        );
        Ok(SeedAnchorSet::from_plans(plans, parameters, store, &stats)?
            .map(|set| set.routing_anchor()))
    }
}

/// One or more index/label anchors for one variable in a multi-variable seed prefix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VariableAnchor {
    pub variable: String,
    pub anchors: Vec<IndexAnchor>,
}

impl VariableAnchor {
    pub fn routing_anchor(&self) -> IndexAnchor {
        self.anchors
            .first()
            .expect("VariableAnchor has at least one anchor")
            .clone()
    }
}

/// One or more index/label anchors on the same variable for router seed routing.
///
/// Expanded to represent multiple independently anchored variables in the
/// leading read prefix. Single-variable callers continue to use the first variable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeedAnchorSet {
    pub variables: Vec<VariableAnchor>,
}

fn has_non_label_anchor(anchor: &VariableAnchor) -> bool {
    anchor.anchors.iter().any(|a| {
        !matches!(
            a,
            IndexAnchor::Label { .. } | IndexAnchor::LabelIntersection { .. }
        )
    })
}

/// Whether every anchor in the set is a plain label (or label-intersection) anchor.
fn all_anchors_label_only(anchors: &[IndexAnchor]) -> bool {
    anchors.iter().all(|a| {
        matches!(
            a,
            IndexAnchor::Label { .. } | IndexAnchor::LabelIntersection { .. }
        )
    })
}

impl SeedAnchorSet {
    /// Leading anchor prefix for seed routing (label + property intersection when present).
    pub fn from_plans(
        plans: &[PhysicalPlan],
        parameters: &BTreeMap<String, Value>,
        store: &RouterStore,
        stats: &RouterGraphStats,
    ) -> Result<Option<Self>, RouterError> {
        let graph_id = stats.graph_id();
        let mut all: Vec<VariableAnchor> = Vec::new();
        for plan in plans {
            if let Some(prefix) =
                parse_seed_anchor_prefix_multi(plan.ops(), parameters, store, stats)?
            {
                all.extend(prefix);
            }
        }
        if all.is_empty() {
            return Ok(None);
        }
        // A multi-variable prefix is only useful when every variable has at
        // least one selective equality/index anchor. Label-only variables would explode the
        // Cartesian product and provide no index path, so fall back to Graph-local execution.
        //
        // Standalone exception (plan 0311): with exactly one live shard there is nothing to
        // fan out — label anchors resolve through the existing label-posting lookup
        // (`collect_label_hits_for_shards` over graph-index `lookup_label`, ADR 0004) and the
        // sole shard executes the remaining labeled scans locally once the wire guard sees
        // effective seeds. Only pure label-only prefixes take this branch: a mixed set would
        // leave a later variable's index anchor unskipped and unserved on the shard. Multi-
        // shard graphs keep the fail-closed None — cross-shard traversal is removed pending
        // the federated-traversal restoration ADR, so those plans stay rejected by the guard.
        //
        // Leading-index exception: on a single live shard, a
        // prefix whose first variable has an index anchor and whose later variables are all
        // label-only seeds just that first variable. The shard skips the seeded anchor (also
        // inside a leading CartesianProduct arm) and scans the labeled variables locally, so
        // `MATCH (a:Film {title_ja: $t}) MATCH (f:Film)` no longer reaches the Graph as an
        // unserved IndexScan. A later index anchor is still never left unserved: any mixed shape
        // other than "index first, labels after" keeps the fail-closed None.
        if all.len() > 1 && !all.iter().all(has_non_label_anchor) {
            let label_only_prefix = all
                .iter()
                .all(|variable| all_anchors_label_only(&variable.anchors));
            let leading_index_then_labels = has_non_label_anchor(&all[0])
                && all[1..]
                    .iter()
                    .all(|variable| all_anchors_label_only(&variable.anchors));
            let single_shard = store
                .list_live_shards_for_graph_id(graph_id)
                .is_ok_and(|shards| shards.len() == 1);
            if !single_shard || !(label_only_prefix || leading_index_then_labels) {
                return Ok(None);
            }
            if leading_index_then_labels {
                all.truncate(1);
            }
        }
        Ok(Some(Self { variables: all }))
    }

    /// Whether every variable is anchored by labels alone, which the shard's own label postings
    /// answer (ADR 0123).
    pub fn is_label_only(&self) -> bool {
        self.variables
            .iter()
            .all(|variable| all_anchors_label_only(&variable.anchors))
    }

    /// Variable of the first anchored variable (backward-compatible accessor).
    #[cfg_attr(not(test), expect(dead_code, reason = "backward-compatible accessor"))]
    pub fn variable(&self) -> &str {
        self.variables[0].variable.as_str()
    }

    /// Anchors of the first anchored variable (backward-compatible accessor).
    pub fn anchors(&self) -> &[IndexAnchor] {
        &self.variables[0].anchors
    }

    /// Representative anchor for [`crate::federation::SeedRouting`].
    pub fn routing_anchor(&self) -> IndexAnchor {
        self.variables[0].routing_anchor()
    }
}

/// Equality `IndexScan` anchor (one property lookup via `lookup_equal`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SeedProbe {
    /// GQL variable to seed (e.g. `"u"` in `MATCH (u {uid: $x})`).
    pub variable: String,
    /// Property name from the plan (router catalog lookup).
    pub property: String,
    /// Interned property id for index canister calls.
    pub property_id: u32,
    /// Router-owned physical posting namespace selected from one Active catalog row.
    pub physical_index_id: PhysicalIndexId,
    /// Index key bytes for `lookup_equal` (`value_to_index_key_bytes` encoding).
    pub payload_bytes: Vec<u8>,
}

/// One-sided ordered range bound carried by a range seed probe.
///
/// A dedicated enum (instead of [`CmpOp`]) keeps `Eq`/`Ne` out of the probe's valid
/// state space and preserves `Hash` on anchor cache keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SeedRangeBound {
    /// Strictly below the encoded bound.
    Lt,
    /// At or below the encoded bound.
    Le,
    /// Strictly above the encoded bound.
    Gt,
    /// At or above the encoded bound.
    Ge,
}

impl SeedRangeBound {
    /// `Some` only for one-sided comparisons; `Eq` and `Ne` are not range bounds.
    pub fn try_from_cmp(cmp: CmpOp) -> Option<Self> {
        match cmp {
            CmpOp::Lt => Some(Self::Lt),
            CmpOp::Le => Some(Self::Le),
            CmpOp::Gt => Some(Self::Gt),
            CmpOp::Ge => Some(Self::Ge),
            CmpOp::Eq | CmpOp::Ne => None,
        }
    }

    /// The equivalent one-sided [`CmpOp`] for comparison-domain bound derivation.
    pub fn to_cmp(self) -> CmpOp {
        match self {
            Self::Lt => CmpOp::Lt,
            Self::Le => CmpOp::Le,
            Self::Gt => CmpOp::Gt,
            Self::Ge => CmpOp::Ge,
        }
    }
}

/// Ordered range `IndexScan` anchor (`lookup_range`, one-sided bound).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct RangeSeedProbe {
    /// GQL variable to seed.
    pub variable: String,
    /// Property name from the plan (router catalog lookup).
    pub property: String,
    /// Interned property id for index canister calls.
    pub property_id: u32,
    /// Router-owned physical posting namespace selected from one Active catalog row.
    pub physical_index_id: PhysicalIndexId,
    /// Encoded bound bytes (`value_to_index_key_bytes` encoding).
    pub bound_bytes: Vec<u8>,
    /// Bound comparison direction.
    pub bound: SeedRangeBound,
}

/// Text prefix `IndexScan` anchor (`lookup_range` over the encoded TEXT prefix interval).
///
/// Carries the fully encoded pattern key (`[TEXT tag] + escaped pattern + [0, 0]`); the
/// half-open prefix interval is derived at collection time through the shared
/// `gql::text_prefix_range_bounds_for_encoded_key` helper, keeping encoded-key knowledge in
/// `gql::value_index_key`. The struct stays `Hash`-stable for anchor cache keys.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PrefixSeedProbe {
    /// GQL variable to seed.
    pub variable: String,
    /// Property name from the plan (router catalog lookup).
    pub property: String,
    /// Interned property id for index canister calls.
    pub property_id: u32,
    /// Router-owned physical posting namespace selected from one Active catalog row.
    pub physical_index_id: PhysicalIndexId,
    /// Encoded TEXT pattern key including its `[0, 0]` terminator.
    pub pattern_bytes: Vec<u8>,
}

/// Equality `EdgeIndexScan` anchor (`lookup_edge_equal`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct EdgeSeedProbe {
    pub variable: String,
    pub property: String,
    pub property_id: u32,
    /// Router-owned physical posting namespace selected from one Active catalog row.
    pub physical_index_id: PhysicalIndexId,
    pub payload_bytes: Vec<u8>,
    /// Wire label ids to scan in graph-index (ADR 0012); empty means unfiltered.
    pub wire_label_ids: Vec<u16>,
}

/// One-sided ordered range `EdgeIndexScan` anchor (`lookup_edge_range`).
///
/// Carries the encoded bound plus its comparison direction; the comparison-domain interval is
/// derived at collection time through the shared `gql::range_bounds` helper (the same drain+clamp
/// contract as [`RangeSeedProbe`]). The struct stays `Hash`-stable for anchor cache keys.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct EdgeRangeSeedProbe {
    pub variable: String,
    pub property: String,
    pub property_id: u32,
    /// Router-owned physical posting namespace selected from one Active catalog row.
    pub physical_index_id: PhysicalIndexId,
    /// Encoded bound bytes (`value_to_index_key_bytes` encoding).
    pub bound_bytes: Vec<u8>,
    /// Bound comparison direction.
    pub bound: SeedRangeBound,
    /// Wire label ids to scan in graph-index (ADR 0012); empty means unfiltered.
    pub wire_label_ids: Vec<u16>,
}

/// Text prefix `EdgeIndexScan` anchor (`lookup_edge_range`, encoded TEXT prefix interval).
///
/// Carries the stored pattern key; the half-open interval is derived at collection time
/// through the shared `gql::text_prefix_range_bounds_for_encoded_key` helper (the same
/// SSOT contract as [`PrefixSeedProbe`]). The struct stays `Hash`-stable for cache keys.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct EdgePrefixSeedProbe {
    pub variable: String,
    pub property: String,
    pub property_id: u32,
    /// Router-owned physical posting namespace selected from one Active catalog row.
    pub physical_index_id: PhysicalIndexId,
    /// Encoded TEXT pattern key including its `[0, 0]` terminator.
    pub pattern_bytes: Vec<u8>,
    /// Wire label ids to scan in graph-index (ADR 0012); empty means unfiltered.
    pub wire_label_ids: Vec<u16>,
}

impl SeedProbe {
    /// Returns `Some` only when the anchor is a single equality `IndexScan`.
    #[cfg_attr(not(test), expect(dead_code, reason = "test and tooling helper"))]
    pub fn from_plans(
        plans: &[PhysicalPlan],
        parameters: &BTreeMap<String, Value>,
        store: &RouterStore,
        graph_id: GraphId,
    ) -> Result<Option<Self>, RouterError> {
        Ok(
            match IndexAnchor::from_plans(plans, parameters, store, graph_id)? {
                Some(IndexAnchor::Equal(probe)) => Some(probe),
                Some(
                    IndexAnchor::EqualUnion { .. }
                    | IndexAnchor::Range(_)
                    | IndexAnchor::Prefix(_)
                    | IndexAnchor::Intersection { .. }
                    | IndexAnchor::Union { .. }
                    | IndexAnchor::EdgeEqual(_)
                    | IndexAnchor::EdgeEqualUnion { .. }
                    | IndexAnchor::EdgeRange(_)
                    | IndexAnchor::EdgePrefix(_)
                    | IndexAnchor::Label { .. }
                    | IndexAnchor::LabelIntersection { .. },
                )
                | None => None,
            },
        )
    }
}

/// Extract an index anchor from a single-op prefix (`IndexScan` or `IndexIntersection`).
pub(crate) fn index_anchor_from_prefix_ops(
    ops: &[PlanOp],
    parameters: &BTreeMap<String, Value>,
    store: &RouterStore,
    graph_id: GraphId,
) -> Result<Option<IndexAnchor>, RouterError> {
    match ops {
        [] => Ok(None),
        [op] => extract_from_op(op, parameters, store, graph_id),
        [
            PlanOp::EdgeIndexScan {
                variable,
                property,
                value,
                cmp,
                ..
            },
            PlanOp::EdgeBindEndpoints {
                label, direction, ..
            },
        ] => {
            let edge_label = label.as_ref().map(AsRef::as_ref);
            let query_direction = Some(*direction);
            // The prefix arm must precede the equality arm: a TextPrefix bound
            // rides `cmp = Eq` and would otherwise reach `resolve_scan_value`
            // unexpanded, which is a malformed-plan rejection.
            if let ScanValue::TextPrefix(pattern) = value {
                return edge_prefix_anchor(
                    store,
                    graph_id,
                    parameters,
                    EdgeAnchorRequest {
                        variable: variable.as_ref(),
                        property: property.as_ref(),
                        bound: EdgeAnchorBound::Prefix(pattern),
                    },
                    EdgeRangeScope {
                        edge_label,
                        query_direction,
                    },
                );
            }
            match cmp {
                CmpOp::Eq => Ok(Some(match value {
                    ScanValue::InList(elements) => edge_equal_union_anchor(
                        store,
                        graph_id,
                        parameters,
                        EdgeAnchorRequest {
                            variable: variable.as_ref(),
                            property: property.as_ref(),
                            bound: EdgeAnchorBound::Elements(elements),
                        },
                        EdgeRangeScope {
                            edge_label,
                            query_direction,
                        },
                    )?,
                    single => edge_equal_anchor(
                        store,
                        graph_id,
                        parameters,
                        EdgeAnchorRequest {
                            variable: variable.as_ref(),
                            property: property.as_ref(),
                            bound: EdgeAnchorBound::Value(single),
                        },
                        EdgeRangeScope {
                            edge_label,
                            query_direction,
                        },
                    )?,
                })),
                CmpOp::Ne => Ok(None),
                _ => edge_range_anchor(
                    store,
                    graph_id,
                    parameters,
                    EdgeRangeAnchorRequest {
                        variable,
                        property: property.as_ref(),
                        value,
                        cmp: *cmp,
                    },
                    EdgeRangeScope {
                        edge_label,
                        query_direction,
                    },
                ),
            }
        }
        _ => Ok(None),
    }
}

fn resolve_vertex_label_id(
    store: &RouterStore,
    graph_id: GraphId,
    label: &str,
) -> Result<u32, RouterError> {
    Ok(u32::from(
        store
            .lookup_vertex_label_id(graph_id, label)
            .map_err(|_| RouterError::NotFound(format!("label {label}")))?
            .raw(),
    ))
}

/// Catalog context every edge equality seed probe shares: the interned property
/// id, the Active physical posting namespace, and the ADR 0012 wire-label subset.
struct EdgeEqualSeedContext {
    property_id: u32,
    physical_index_id: PhysicalIndexId,
    wire_label_ids: Vec<u16>,
}

fn resolve_edge_equal_seed_context(
    store: &RouterStore,
    graph_id: GraphId,
    property: &str,
    edge_label: Option<&str>,
    query_direction: Option<EdgeDirection>,
) -> Result<EdgeEqualSeedContext, RouterError> {
    let property_id = store
        .lookup_property_id(graph_id, property)
        .map_err(|_| RouterError::NotFound(format!("property {property}")))?
        .raw();
    let edge_label_catalog = edge_label
        .map(|label| {
            store
                .lookup_edge_label_id(graph_id, label)
                .map_err(|_| RouterError::NotFound(format!("edge label {label}")))
        })
        .transpose()?;
    let physical_index_id = indexed_catalog::active_edge_physical_index(
        graph_id,
        edge_label_catalog.map(gleaph_graph_kernel::entry::EdgeLabelId::raw),
        PropertyId::from_raw(property_id),
        query_direction,
    )?;
    let wire_label_ids = match (edge_label_catalog, query_direction) {
        (Some(catalog), Some(direction)) => wire_labels_for_query(catalog, direction),
        _ => Vec::new(),
    };
    Ok(EdgeEqualSeedContext {
        property_id,
        physical_index_id,
        wire_label_ids,
    })
}

fn edge_equal_anchor(
    store: &RouterStore,
    graph_id: GraphId,
    params: &BTreeMap<String, Value>,
    request: EdgeAnchorRequest<'_>,
    scope: EdgeRangeScope<'_>,
) -> Result<IndexAnchor, RouterError> {
    let EdgeAnchorRequest {
        variable,
        property,
        bound,
    } = request;
    let EdgeAnchorBound::Value(value) = bound else {
        unreachable!("the caller picks the variant that matches its bound")
    };
    let EdgeRangeScope {
        edge_label,
        query_direction,
    } = scope;
    let payload_bytes = resolve_scan_value(value, params)?
        .ok_or_else(|| RouterError::InvalidArgument("missing seed parameter".into()))?;
    let ctx =
        resolve_edge_equal_seed_context(store, graph_id, property, edge_label, query_direction)?;
    Ok(IndexAnchor::EdgeEqual(EdgeSeedProbe {
        variable: variable.to_string(),
        property: property.to_string(),
        property_id: ctx.property_id,
        physical_index_id: ctx.physical_index_id,
        payload_bytes,
        wire_label_ids: ctx.wire_label_ids,
    }))
}

/// Build the union-of-point-probes anchor for a leading equality `EdgeIndexScan`
/// whose bound is [`ScanValue::InList`] (the edge-side twin of [`equal_union_anchor`]).
///
/// Each element resolves independently; Null elements contribute no probe because
/// no posting can equal them, while unencodable or missing-parameter elements fail
/// closed through [`resolve_scan_value`]. An empty probe list is kept: the union of
/// nothing matches zero rows, which mirrors `e.prop IN []` semantics. The union is
/// built before [`resolve_scan_value`] can see an `InList` bound, keeping that arm
/// a malformed-plan rejection.
fn edge_equal_union_anchor(
    store: &RouterStore,
    graph_id: GraphId,
    params: &BTreeMap<String, Value>,
    request: EdgeAnchorRequest<'_>,
    scope: EdgeRangeScope<'_>,
) -> Result<IndexAnchor, RouterError> {
    let EdgeAnchorRequest {
        variable,
        property,
        bound,
    } = request;
    let EdgeAnchorBound::Elements(elements) = bound else {
        unreachable!("the caller picks the variant that matches its bound")
    };
    let EdgeRangeScope {
        edge_label,
        query_direction,
    } = scope;
    let ctx =
        resolve_edge_equal_seed_context(store, graph_id, property, edge_label, query_direction)?;
    let mut probes = Vec::with_capacity(elements.len());
    for element in elements {
        let Some(payload_bytes) = resolve_scan_value(element, params)? else {
            continue;
        };
        probes.push(EdgeSeedProbe {
            variable: variable.to_string(),
            property: property.to_string(),
            property_id: ctx.property_id,
            physical_index_id: ctx.physical_index_id,
            payload_bytes,
            wire_label_ids: ctx.wire_label_ids.clone(),
        });
    }
    Ok(IndexAnchor::EdgeEqualUnion {
        variable: variable.to_string(),
        probes,
    })
}

fn variable_from_expr(expr: &Expr) -> Option<&str> {
    match &expr.kind {
        ExprKind::Variable(name) => Some(name.as_str()),
        _ => None,
    }
}

/// Build an edge range anchor from a leading non-Eq `EdgeIndexScan` bound.
///
/// Returns `Ok(None)` when the literal's comparison domain cannot form a domain-clamped
/// interval (Bool/List/Record/Path/Extension/Duration): such predicates cannot seed a
/// shard and must be answered by the non-index filter path instead.
/// The predicate an edge range anchor is built from: the binding and property it constrains, the literal, and the comparison.
///
/// `property` and `variable` are both strings and `value` carries the literal, so as positional arguments a call could put one where the
/// other belongs; the direction scope below is the other half of the question.
struct EdgeRangeAnchorRequest<'a> {
    variable: &'a str,
    property: &'a str,
    value: &'a ScanValue,
    cmp: CmpOp,
}

/// The binding and property one edge anchor constrains, plus the bound it is built from.
///
/// `variable` and `property` are both strings and the bound is one of three `ScanValue` shapes; as positional arguments a call site
/// could put the property where the binding belongs and nothing would notice.
struct EdgeAnchorRequest<'a> {
    variable: &'a str,
    property: &'a str,
    bound: EdgeAnchorBound<'a>,
}

/// The one bound an edge anchor is built from.
enum EdgeAnchorBound<'a> {
    /// A single equality bound.
    Value(&'a ScanValue),
    /// A union of point probes.
    Elements(&'a [ScanValue]),
    /// A TEXT prefix bound.
    Prefix(&'a ScanValue),
}

/// Which edge direction the anchor is scoped to, when the scan proved one.
struct EdgeRangeScope<'a> {
    edge_label: Option<&'a str>,
    query_direction: Option<EdgeDirection>,
}

fn edge_range_anchor(
    store: &RouterStore,
    graph_id: GraphId,
    params: &BTreeMap<String, Value>,
    request: EdgeRangeAnchorRequest<'_>,
    scope: EdgeRangeScope<'_>,
) -> Result<Option<IndexAnchor>, RouterError> {
    let EdgeRangeAnchorRequest {
        variable,
        property,
        value,
        cmp,
    } = request;
    let EdgeRangeScope {
        edge_label,
        query_direction,
    } = scope;
    let Some(bound) = SeedRangeBound::try_from_cmp(cmp) else {
        return Err(RouterError::InvalidArgument(format!(
            "edge range seed anchor requires a one-sided comparison, got {cmp:?}"
        )));
    };
    let bound_bytes = resolve_scan_value(value, params)?
        .ok_or_else(|| RouterError::InvalidArgument("missing seed parameter".into()))?;
    if leaph_gql::value_index_key::range_bounds_for_encoded_key(&bound_bytes, bound.to_cmp())
        .is_err()
    {
        return Ok(None);
    }
    let property_id = store
        .lookup_property_id(graph_id, property)
        .map_err(|_| RouterError::NotFound(format!("property {property}")))?
        .raw();
    let edge_label_id = edge_label
        .map(|label| {
            store
                .lookup_edge_label_id(graph_id, label)
                .map(gleaph_graph_kernel::entry::EdgeLabelId::raw)
                .map_err(|_| RouterError::NotFound(format!("edge label {label}")))
        })
        .transpose()?;
    let physical_index_id = indexed_catalog::active_edge_physical_index(
        graph_id,
        edge_label_id,
        PropertyId::from_raw(property_id),
        query_direction,
    )?;
    let wire_label_ids = match (edge_label, query_direction) {
        (Some(label), Some(direction)) => {
            let catalog = store
                .lookup_edge_label_id(graph_id, label)
                .map_err(|_| RouterError::NotFound(format!("edge label {label}")))?;
            wire_labels_for_query(catalog, direction)
        }
        _ => Vec::new(),
    };
    Ok(Some(IndexAnchor::EdgeRange(EdgeRangeSeedProbe {
        variable: variable.to_string(),
        property: property.to_string(),
        property_id,
        physical_index_id,
        bound_bytes,
        bound,
        wire_label_ids,
    })))
}

/// Build an edge text-prefix anchor from a leading `EdgeIndexScan` whose bound is
/// [`ScanValue::TextPrefix`].
///
/// Returns `Ok(None)` when the resolved pattern is Null or cannot form a TEXT
/// prefix interval (non-TEXT domain, malformed encoded key): such predicates
/// seed no rows through the prefix path and must be answered by the non-index
/// filter path instead. Catalog resolution reuses the shared edge seed context.
fn edge_prefix_anchor(
    store: &RouterStore,
    graph_id: GraphId,
    params: &BTreeMap<String, Value>,
    request: EdgeAnchorRequest<'_>,
    scope: EdgeRangeScope<'_>,
) -> Result<Option<IndexAnchor>, RouterError> {
    let EdgeAnchorRequest {
        variable,
        property,
        bound,
    } = request;
    let EdgeAnchorBound::Prefix(pattern) = bound else {
        unreachable!("the caller picks the variant that matches its bound")
    };
    let EdgeRangeScope {
        edge_label,
        query_direction,
    } = scope;
    let Some(pattern_bytes) = resolve_scan_value(pattern, params)? else {
        // A Null pattern matches no row under three-valued logic; the residual
        // filter path answers the predicate without a seed.
        return Ok(None);
    };
    if leaph_gql::value_index_key::text_prefix_range_bounds_for_encoded_key(&pattern_bytes).is_err()
    {
        return Ok(None);
    }
    let ctx =
        resolve_edge_equal_seed_context(store, graph_id, property, edge_label, query_direction)?;
    Ok(Some(IndexAnchor::EdgePrefix(EdgePrefixSeedProbe {
        variable: variable.to_string(),
        property: property.to_string(),
        property_id: ctx.property_id,
        physical_index_id: ctx.physical_index_id,
        pattern_bytes,
        wire_label_ids: ctx.wire_label_ids,
    })))
}

/// Leading plan ops that establish index/label membership for one variable.
/// Parse a leading read prefix into one `VariableAnchor` per independently anchored
/// variable. Only contiguous leading anchor ops on distinct variables are extracted; the first
/// non-anchor op or the first unsupported op stops parsing for that variable group.
///
/// The implementation is intentionally conservative. Correlated predicates,
/// optional bindings, and unsupported joins stop extraction so the caller falls back to Graph-local
/// execution rather than emitting a partial or wrong seed relation.
pub(crate) fn parse_seed_anchor_prefix_multi(
    ops: &[PlanOp],
    params: &BTreeMap<String, Value>,
    store: &RouterStore,
    stats: &RouterGraphStats,
) -> Result<Option<Vec<VariableAnchor>>, RouterError> {
    let mut variables: Vec<VariableAnchor> = Vec::new();
    let mut i = 0usize;
    while i < ops.len() {
        // Disconnected MATCH paths are planned as a CartesianProduct of
        // independent leading scans. Recurse into each arm so the Router can still resolve a
        // complete-row seed relation across the disconnected variables.
        if let PlanOp::CartesianProduct { left, right } = &ops[i] {
            let left_vars = parse_seed_anchor_prefix_multi(left, params, store, stats)?;
            let right_vars = parse_seed_anchor_prefix_multi(right, params, store, stats)?;
            if let (Some(left_vars), Some(right_vars)) = (left_vars, right_vars) {
                let mut seen: BTreeSet<String> =
                    variables.iter().map(|v| v.variable.clone()).collect();
                let mut added_any = false;
                // CartesianProduct arms are expected to be variable-disjoint.
                // A duplicate variable means the planner produced an unsupported shape; stop
                // extraction so the caller falls back to Graph-local execution instead of
                // merging potentially conflicting anchors for the same variable.
                for v in left_vars.into_iter().chain(right_vars) {
                    if !seen.insert(v.variable.clone()) {
                        break;
                    }
                    variables.push(v);
                    added_any = true;
                }
                if added_any {
                    i += 1;
                    continue;
                }
            }
            break;
        }

        // Try to extract the next variable's anchor prefix starting at `i`.
        let prefix = parse_seed_anchor_prefix_single(&ops[i..], params, store, stats)?;
        let Some(prefix) = prefix else {
            break;
        };
        if prefix.is_empty() {
            break;
        }
        let variable = prefix[0].variable().to_string();
        // Reject duplicate variables in the prefix.
        if variables.iter().any(|v| v.variable == variable) {
            break;
        }
        // Advance by the number of ops consumed for this variable. We approximate by walking
        // forward while ops still belong to the same variable or are skippable structural ops.
        let consumed = consumed_anchor_ops(&ops[i..], &variable);
        variables.push(VariableAnchor {
            variable,
            anchors: prefix,
        });
        i += consumed.max(1);
    }
    if variables.is_empty() {
        Ok(None)
    } else {
        Ok(Some(variables))
    }
}

/// Count how many leading ops of `ops` were consumed by the anchor prefix for `variable`.
/// Stops at the first op that either belongs to a different anchored variable or is not a
/// seed-skippable structural op (`PropertyFilter` on the same variable).
fn consumed_anchor_ops(ops: &[PlanOp], variable: &str) -> usize {
    let mut i = 0usize;
    while i < ops.len() {
        match &ops[i] {
            PlanOp::NodeScan {
                label: Some(_),
                variable: v,
                ..
            } if v.as_ref() == variable => i += 1,
            PlanOp::IndexScan { variable: v, .. }
            | PlanOp::IndexIntersection { variable: v, .. }
            | PlanOp::IndexUnion { variable: v, .. }
                if v.as_ref() == variable =>
            {
                i += 1;
            }
            PlanOp::EdgeIndexScan { variable: v, .. } if v.as_ref() == variable => {
                // EdgeIndexScan is always the last anchor op for its variable.
                return i
                    + 1
                    + usize::from(
                        ops.get(i + 1)
                            .is_some_and(|op| matches!(op, PlanOp::EdgeBindEndpoints { .. })),
                    );
            }
            PlanOp::PropertyFilter { predicates, .. } => {
                // A PropertyFilter is part of the anchor prefix only when every predicate
                // refers to the current variable and strengthens an existing anchor.
                let all_same_var = predicates.iter().all(|pred| {
                    anchor_from_property_predicate_target_variable(pred) == Some(variable)
                });
                if all_same_var {
                    i += 1;
                } else {
                    return i;
                }
            }
            _ => return i,
        }
    }
    i
}

/// If the predicate is a supported seed anchor predicate, return the target variable name.
fn anchor_from_property_predicate_target_variable(predicate: &Expr) -> Option<&str> {
    match &predicate.kind {
        ExprKind::IsLabeled {
            expr,
            label: LabelExpr::Name(_),
            negated: false,
        } => variable_from_expr(expr),
        ExprKind::Compare {
            left,
            op: CmpOp::Eq,
            ..
        } => {
            if let ExprKind::PropertyAccess { expr, .. } = &left.kind {
                variable_from_expr(expr)
            } else {
                None
            }
        }
        _ => None,
    }
}

pub(crate) fn parse_seed_anchor_prefix_single(
    ops: &[PlanOp],
    params: &BTreeMap<String, Value>,
    store: &RouterStore,
    stats: &RouterGraphStats,
) -> Result<Option<Vec<IndexAnchor>>, RouterError> {
    let graph_id = stats.graph_id();
    if ops.is_empty() {
        return Ok(None);
    }
    if ops.len() == 1 {
        return match &ops[0] {
            PlanOp::NodeScan { label: None, .. } => Ok(None),
            PlanOp::NodeScan {
                label: Some(label),
                variable,
                ..
            } => Ok(Some(vec![label_anchor(
                store,
                graph_id,
                label.as_ref(),
                variable,
            )?])),
            _ => match index_anchor_from_prefix_ops(ops, params, store, graph_id)? {
                Some(anchor) => Ok(Some(vec![anchor])),
                None => Ok(None),
            },
        };
    }

    let mut anchors = Vec::new();
    let mut bound_var: Option<String> = None;
    let mut multi_variable = false;
    let mut i = 0;
    while i < ops.len() {
        match &ops[i] {
            PlanOp::NodeScan {
                label: Some(label),
                variable,
                ..
            } => {
                if !record_bound_var(&mut bound_var, variable)? {
                    break;
                }
                push_unique_anchor(
                    &mut anchors,
                    label_anchor(store, graph_id, label.as_ref(), variable)?,
                );
            }
            PlanOp::NodeScan { label: None, .. } => break,
            PlanOp::IndexScan {
                variable,
                property,
                value,
                cmp,
                ..
            } if matches!(
                cmp,
                CmpOp::Eq | CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge
            ) =>
            {
                if !record_bound_var(&mut bound_var, variable)? {
                    break;
                }
                if let Some(anchor) = vertex_scan_anchor(
                    store,
                    graph_id,
                    params,
                    VertexScan {
                        variable,
                        property,
                        value,
                        cmp: *cmp,
                    },
                )? {
                    push_unique_anchor(&mut anchors, anchor);
                }
            }
            PlanOp::IndexUnion { variable, arms, .. } => {
                if !record_bound_var(&mut bound_var, variable)? {
                    break;
                }
                if let Some(anchor) = union_anchor(store, graph_id, params, variable, arms)? {
                    push_unique_anchor(&mut anchors, anchor);
                }
            }
            PlanOp::IndexIntersection {
                variable, scans, ..
            } if scans.len() >= 2 && scans.iter().all(|scan| scan.cmp == CmpOp::Eq) => {
                if !record_bound_var(&mut bound_var, variable)? {
                    break;
                }
                let mut specs = Vec::with_capacity(scans.len());
                for scan in scans {
                    let payload_bytes =
                        resolve_scan_value(&scan.value, params)?.ok_or_else(|| {
                            RouterError::InvalidArgument("missing seed parameter".into())
                        })?;
                    let property_id = store
                        .lookup_property_id(graph_id, scan.property.as_ref())
                        .map_err(|_| {
                            RouterError::NotFound(format!("property {}", scan.property.as_ref()))
                        })?
                        .raw();
                    let physical_index_id = indexed_catalog::active_vertex_physical_index(
                        graph_id,
                        None,
                        PropertyId::from_raw(property_id),
                    )?;
                    specs.push(IndexEqualSpec::vertex(
                        physical_index_id,
                        property_id,
                        payload_bytes,
                    ));
                }
                push_unique_anchor(
                    &mut anchors,
                    IndexAnchor::Intersection {
                        variable: variable.to_string(),
                        specs,
                    },
                );
            }
            PlanOp::EdgeIndexScan {
                variable,
                property,
                value,
                cmp,
                ..
            } => {
                if !record_bound_var(&mut bound_var, variable)? {
                    break;
                }
                let edge_label = ops.get(i + 1).and_then(|next| match next {
                    PlanOp::EdgeBindEndpoints {
                        label: Some(label),
                        direction,
                        ..
                    } => Some((label.as_ref(), *direction)),
                    _ => None,
                });
                // The prefix arm must precede the equality arm: a TextPrefix
                // bound rides `cmp = Eq` and would otherwise reach
                // `resolve_scan_value` unexpanded, which is a malformed-plan
                // rejection. Mirrors the vertex IndexScan ordering above.
                if let (CmpOp::Eq, ScanValue::TextPrefix(pattern)) = (cmp, value) {
                    if let Some(anchor) = edge_prefix_anchor(
                        store,
                        graph_id,
                        params,
                        EdgeAnchorRequest {
                            variable: variable.as_ref(),
                            property: property.as_ref(),
                            bound: EdgeAnchorBound::Prefix(pattern),
                        },
                        EdgeRangeScope {
                            edge_label: edge_label.map(|(label, _)| label),
                            query_direction: edge_label.map(|(_, direction)| direction),
                        },
                    )? {
                        push_unique_anchor(&mut anchors, anchor);
                    }
                    break;
                }
                let anchor = match cmp {
                    CmpOp::Eq => Some(match value {
                        ScanValue::InList(elements) => edge_equal_union_anchor(
                            store,
                            graph_id,
                            params,
                            EdgeAnchorRequest {
                                variable: variable.as_ref(),
                                property: property.as_ref(),
                                bound: EdgeAnchorBound::Elements(elements),
                            },
                            EdgeRangeScope {
                                edge_label: edge_label.map(|(label, _)| label),
                                query_direction: edge_label.map(|(_, direction)| direction),
                            },
                        )?,
                        single => edge_equal_anchor(
                            store,
                            graph_id,
                            params,
                            EdgeAnchorRequest {
                                variable: variable.as_ref(),
                                property: property.as_ref(),
                                bound: EdgeAnchorBound::Value(single),
                            },
                            EdgeRangeScope {
                                edge_label: edge_label.map(|(label, _)| label),
                                query_direction: edge_label.map(|(_, direction)| direction),
                            },
                        )?,
                    }),
                    CmpOp::Ne => None,
                    _ => edge_range_anchor(
                        store,
                        graph_id,
                        params,
                        EdgeRangeAnchorRequest {
                            variable,
                            property: property.as_ref(),
                            value,
                            cmp: *cmp,
                        },
                        EdgeRangeScope {
                            edge_label: edge_label.map(|(label, _)| label),
                            query_direction: edge_label.map(|(_, direction)| direction),
                        },
                    )?,
                };
                if let Some(anchor) = anchor {
                    push_unique_anchor(&mut anchors, anchor);
                }
                break;
            }
            PlanOp::IndexScan { .. } | PlanOp::IndexIntersection { .. } => {
                break;
            }
            PlanOp::PropertyFilter { predicates, .. } => {
                for predicate in predicates {
                    if let Some(anchor) = anchor_from_property_predicate(
                        predicate,
                        bound_var.as_deref(),
                        params,
                        store,
                        stats,
                    )? {
                        if !record_bound_var(&mut bound_var, anchor.variable())? {
                            multi_variable = true;
                            break;
                        }
                        push_unique_anchor(&mut anchors, anchor);
                    }
                }
                if multi_variable {
                    break;
                }
            }
            _ => break,
        }
        i += 1;
    }
    if anchors.is_empty() {
        Ok(None)
    } else {
        Ok(Some(collapse_label_anchors(anchors)))
    }
}

fn collapse_label_anchors(anchors: Vec<IndexAnchor>) -> Vec<IndexAnchor> {
    let mut label_entries = Vec::new();
    let mut other = Vec::new();
    for anchor in anchors {
        match anchor {
            IndexAnchor::Label {
                vertex_label_id,
                variable,
            } => label_entries.push((variable, vertex_label_id)),
            other_anchor => other.push(other_anchor),
        }
    }
    if label_entries.len() < 2 {
        let mut out: Vec<IndexAnchor> = label_entries
            .into_iter()
            .map(|(variable, vertex_label_id)| IndexAnchor::Label {
                variable,
                vertex_label_id,
            })
            .collect();
        out.extend(other);
        return out;
    }
    label_entries.sort_by_key(|(_, id)| *id);
    label_entries.dedup_by_key(|(_, id)| *id);
    let variable = label_entries[0].0.clone();
    let vertex_label_ids: Vec<u32> = label_entries.into_iter().map(|(_, id)| id).collect();
    let mut out = vec![IndexAnchor::LabelIntersection {
        variable,
        vertex_label_ids,
    }];
    out.extend(other);
    out
}

fn record_bound_var(
    bound_var: &mut Option<String>,
    variable: impl AsRef<str>,
) -> Result<bool, RouterError> {
    if let Some(existing) = bound_var {
        if existing != variable.as_ref() {
            return Ok(false);
        }
    } else {
        *bound_var = Some(variable.as_ref().to_string());
    }
    Ok(true)
}

fn label_anchor(
    store: &RouterStore,
    graph_id: GraphId,
    label: &str,
    variable: impl AsRef<str>,
) -> Result<IndexAnchor, RouterError> {
    Ok(IndexAnchor::Label {
        variable: variable.as_ref().to_string(),
        vertex_label_id: resolve_vertex_label_id(store, graph_id, label)?,
    })
}

/// One vertex `IndexScan` probe as the planner wrote it.
struct VertexScan<'a> {
    variable: &'a str,
    property: &'a str,
    value: &'a ScanValue,
    cmp: CmpOp,
}

/// The seed anchor for one vertex index probe: an equality, an IN-list union, a one-sided range or
/// a text prefix. `None` when the probe cannot seed (a `<>` probe, a Null prefix, an unsupported
/// range domain), so the Graph runs the scan itself.
fn vertex_scan_anchor(
    store: &RouterStore,
    graph_id: GraphId,
    params: &BTreeMap<String, Value>,
    scan: VertexScan<'_>,
) -> Result<Option<IndexAnchor>, RouterError> {
    let VertexScan {
        variable,
        property,
        value,
        cmp,
    } = scan;
    match (cmp, value) {
        // The prefix arm must precede the equality arm: a TextPrefix bound rides `cmp = Eq`
        // and would otherwise reach `resolve_scan_value` unexpanded, which is a malformed-plan
        // rejection.
        (CmpOp::Eq, ScanValue::TextPrefix(pattern)) => {
            prefix_anchor(store, graph_id, params, variable, property, pattern)
        }
        (CmpOp::Eq, ScanValue::InList(elements)) => equal_union_anchor(
            store,
            graph_id,
            params,
            &Str::from(variable),
            &Str::from(property),
            elements,
        ),
        (CmpOp::Eq, single) => {
            equal_anchor(store, graph_id, params, variable, property, single).map(Some)
        }
        (CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge, bound) => {
            range_anchor(store, graph_id, params, variable, property, bound, cmp)
        }
        _ => Ok(None),
    }
}

/// The seed anchor for an `IndexUnion`: every arm's anchor, or `None` when any arm cannot seed
/// (the Graph then runs the union itself; seeding fewer arms would drop their rows).
fn union_anchor(
    store: &RouterStore,
    graph_id: GraphId,
    params: &BTreeMap<String, Value>,
    variable: &str,
    arms: &[IndexScanSpec],
) -> Result<Option<IndexAnchor>, RouterError> {
    let mut anchors = Vec::with_capacity(arms.len());
    for arm in arms {
        let Some(anchor) = vertex_scan_anchor(
            store,
            graph_id,
            params,
            VertexScan {
                variable,
                property: arm.property.as_ref(),
                value: &arm.value,
                cmp: arm.cmp,
            },
        )?
        else {
            return Ok(None);
        };
        anchors.push(anchor);
    }
    Ok(Some(IndexAnchor::Union {
        variable: variable.to_owned(),
        arms: anchors,
    }))
}

fn equal_anchor(
    store: &RouterStore,
    graph_id: GraphId,
    params: &BTreeMap<String, Value>,
    variable: impl AsRef<str>,
    property: &str,
    value: &ScanValue,
) -> Result<IndexAnchor, RouterError> {
    let payload_bytes = resolve_scan_value(value, params)?
        .ok_or_else(|| RouterError::InvalidArgument("missing seed parameter".into()))?;
    let property_id = store
        .lookup_property_id(graph_id, property)
        .map_err(|_| RouterError::NotFound(format!("property {property}")))?
        .raw();
    let physical_index_id = indexed_catalog::active_vertex_physical_index(
        graph_id,
        None,
        PropertyId::from_raw(property_id),
    )?;
    Ok(IndexAnchor::Equal(SeedProbe {
        variable: variable.as_ref().to_string(),
        property: property.to_string(),
        property_id,
        physical_index_id,
        payload_bytes,
    }))
}

/// Build a range anchor from a leading non-Eq `IndexScan` bound.
///
/// Returns `Ok(None)` when the literal's comparison domain cannot form a domain-clamped
/// interval (Bool/List/Record/Path/Extension/Duration): such predicates cannot seed a
/// shard and must be answered by the non-index filter path instead.
fn range_anchor(
    store: &RouterStore,
    graph_id: GraphId,
    params: &BTreeMap<String, Value>,
    variable: &str,
    property: &str,
    value: &ScanValue,
    cmp: CmpOp,
) -> Result<Option<IndexAnchor>, RouterError> {
    let Some(bound) = SeedRangeBound::try_from_cmp(cmp) else {
        return Err(RouterError::InvalidArgument(format!(
            "range seed anchor requires a one-sided comparison, got {cmp:?}"
        )));
    };
    let bound_bytes = resolve_scan_value(value, params)?
        .ok_or_else(|| RouterError::InvalidArgument("missing seed parameter".into()))?;
    if leaph_gql::value_index_key::range_bounds_for_encoded_key(&bound_bytes, bound.to_cmp())
        .is_err()
    {
        return Ok(None);
    }
    let property_id = store
        .lookup_property_id(graph_id, property)
        .map_err(|_| RouterError::NotFound(format!("property {property}")))?
        .raw();
    let physical_index_id = indexed_catalog::active_vertex_physical_index(
        graph_id,
        None,
        PropertyId::from_raw(property_id),
    )?;
    Ok(Some(IndexAnchor::Range(RangeSeedProbe {
        variable: variable.to_string(),
        property: property.to_string(),
        property_id,
        physical_index_id,
        bound_bytes,
        bound,
    })))
}

/// Build a text prefix anchor from a leading `IndexScan` whose bound is
/// [`ScanValue::TextPrefix`].
///
/// Returns `Ok(None)` when the resolved pattern is Null or cannot form a TEXT
/// prefix interval (non-TEXT domain, malformed encoded key): such predicates
/// seed no rows through the prefix path and must be answered by the non-index
/// filter path instead.
fn prefix_anchor(
    store: &RouterStore,
    graph_id: GraphId,
    params: &BTreeMap<String, Value>,
    variable: &str,
    property: &str,
    pattern: &ScanValue,
) -> Result<Option<IndexAnchor>, RouterError> {
    let Some(pattern_bytes) = resolve_scan_value(pattern, params)? else {
        // A Null pattern matches no row under three-valued logic; the residual
        // filter path answers the predicate without a seed.
        return Ok(None);
    };
    if leaph_gql::value_index_key::text_prefix_range_bounds_for_encoded_key(&pattern_bytes).is_err()
    {
        return Ok(None);
    }
    let property_id = store
        .lookup_property_id(graph_id, property)
        .map_err(|_| RouterError::NotFound(format!("property {property}")))?
        .raw();
    let physical_index_id = indexed_catalog::active_vertex_physical_index(
        graph_id,
        None,
        PropertyId::from_raw(property_id),
    )?;
    Ok(Some(IndexAnchor::Prefix(PrefixSeedProbe {
        variable: variable.to_string(),
        property: property.to_string(),
        property_id,
        physical_index_id,
        pattern_bytes,
    })))
}

fn anchor_from_property_predicate(
    predicate: &Expr,
    bound_var: Option<&str>,
    params: &BTreeMap<String, Value>,
    store: &RouterStore,
    stats: &RouterGraphStats,
) -> Result<Option<IndexAnchor>, RouterError> {
    match &predicate.kind {
        ExprKind::IsLabeled {
            expr,
            label: LabelExpr::Name(label),
            negated: false,
        } => {
            let Some(variable) = variable_from_expr(expr) else {
                return Ok(None);
            };
            if bound_var.is_some_and(|v| v != variable) {
                return Ok(None);
            }
            Ok(Some(label_anchor(
                store,
                stats.graph_id(),
                label,
                variable,
            )?))
        }
        ExprKind::Compare {
            left,
            op: CmpOp::Eq,
            right,
        } => {
            let Some((variable, property)) = indexed_property_access(left, stats) else {
                return Ok(None);
            };
            if bound_var.is_some_and(|v| v != variable) {
                return Ok(None);
            }
            let payload_bytes = value_to_index_key_bytes(expr_literal_or_param(right, params)?)
                .map_err(|_| {
                    RouterError::InvalidArgument("seed filter value is not indexable".into())
                })?
                .ok_or_else(|| RouterError::InvalidArgument("seed filter rejects null".into()))?;
            validate_index_value_key_bytes(&payload_bytes).map_err(|_| {
                RouterError::InvalidArgument("index value key exceeds maximum encoded size".into())
            })?;
            let property_id = store
                .lookup_property_id(stats.graph_id(), &property)
                .map_err(|_| RouterError::NotFound(format!("property {property}")))?
                .raw();
            let physical_index_id = indexed_catalog::active_vertex_physical_index(
                stats.graph_id(),
                None,
                PropertyId::from_raw(property_id),
            )?;
            Ok(Some(IndexAnchor::Equal(SeedProbe {
                variable,
                property,
                property_id,
                physical_index_id,
                payload_bytes,
            })))
        }
        _ => Ok(None),
    }
}

fn indexed_property_access(expr: &Expr, stats: &RouterGraphStats) -> Option<(String, String)> {
    match &expr.kind {
        ExprKind::PropertyAccess { expr, property } => {
            let variable = variable_from_expr(expr)?.to_string();
            if stats.is_vertex_property_indexed(property) {
                Some((variable, property.clone()))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn expr_literal_or_param<'a>(
    expr: &'a Expr,
    params: &'a BTreeMap<String, Value>,
) -> Result<&'a Value, RouterError> {
    match &expr.kind {
        ExprKind::Literal(value) => Ok(value),
        // The parser stores parameter names with the `$` sigil (`Parameter("$k")`) while the
        // wire params map is keyed by the bare name (the convention shared by the Graph
        // executor, text_score, and search resolutions). Strip the sigil so a Router seed
        // anchor and the downstream Graph dispatch resolve the same blob.
        ExprKind::Parameter(name) => params
            .get(name.strip_prefix('$').unwrap_or(name.as_str()))
            .ok_or_else(|| RouterError::InvalidArgument("missing seed parameter".into())),
        _ => Err(RouterError::InvalidArgument(
            "seed filter expects literal or parameter".into(),
        )),
    }
}

fn push_unique_anchor(anchors: &mut Vec<IndexAnchor>, anchor: IndexAnchor) -> bool {
    if anchors
        .iter()
        .any(|existing| same_anchor_restriction(existing, &anchor))
    {
        return false;
    }
    anchors.push(anchor);
    true
}

fn same_anchor_restriction(left: &IndexAnchor, right: &IndexAnchor) -> bool {
    match (left, right) {
        (
            IndexAnchor::Label {
                vertex_label_id: l, ..
            },
            IndexAnchor::Label {
                vertex_label_id: r, ..
            },
        ) => l == r,
        (
            IndexAnchor::Equal(SeedProbe {
                property_id: l,
                payload_bytes: lb,
                ..
            }),
            IndexAnchor::Equal(SeedProbe {
                property_id: r,
                payload_bytes: rb,
                ..
            }),
        ) => l == r && lb == rb,
        _ => false,
    }
}

fn extract_from_ops(
    ops: &[PlanOp],
    parameters: &BTreeMap<String, Value>,
    store: &RouterStore,
    graph_id: GraphId,
) -> Result<Option<IndexAnchor>, RouterError> {
    for op in ops {
        if let Some(anchor) = extract_from_op(op, parameters, store, graph_id)? {
            return Ok(Some(anchor));
        }
    }
    Ok(None)
}

fn extract_from_op(
    op: &PlanOp,
    parameters: &BTreeMap<String, Value>,
    store: &RouterStore,
    graph_id: GraphId,
) -> Result<Option<IndexAnchor>, RouterError> {
    match op {
        PlanOp::IndexIntersection {
            variable, scans, ..
        } if scans.len() >= 2 => {
            let mut specs = Vec::with_capacity(scans.len());
            for scan in scans {
                if scan.cmp != CmpOp::Eq {
                    return Ok(None);
                }
                let payload_bytes = resolve_scan_value(&scan.value, parameters)?
                    .ok_or_else(|| RouterError::InvalidArgument("missing seed parameter".into()))?;
                let property_id = store
                    .lookup_property_id(graph_id, scan.property.as_ref())
                    .map_err(|_| {
                        RouterError::NotFound(format!("property {}", scan.property.as_ref()))
                    })?
                    .raw();
                let physical_index_id = indexed_catalog::active_vertex_physical_index(
                    graph_id,
                    None,
                    PropertyId::from_raw(property_id),
                )?;
                specs.push(IndexEqualSpec::vertex(
                    physical_index_id,
                    property_id,
                    payload_bytes,
                ));
            }
            Ok(Some(IndexAnchor::Intersection {
                variable: variable.to_string(),
                specs,
            }))
        }
        PlanOp::NodeScan {
            variable,
            label: Some(label),
            ..
        } => Ok(Some(IndexAnchor::Label {
            variable: variable.to_string(),
            vertex_label_id: resolve_vertex_label_id(store, graph_id, label.as_ref())?,
        })),
        PlanOp::IndexScan {
            variable,
            property,
            value,
            cmp,
            ..
        } => vertex_scan_anchor(
            store,
            graph_id,
            parameters,
            VertexScan {
                variable,
                property,
                value,
                cmp: *cmp,
            },
        ),
        PlanOp::IndexUnion { variable, arms, .. } => {
            union_anchor(store, graph_id, parameters, variable, arms)
        }
        PlanOp::EdgeIndexScan {
            variable,
            property,
            value: ScanValue::TextPrefix(pattern),
            cmp: CmpOp::Eq,
            ..
        } => edge_prefix_anchor(
            store,
            graph_id,
            parameters,
            EdgeAnchorRequest {
                variable: variable.as_ref(),
                property: property.as_ref(),
                bound: EdgeAnchorBound::Prefix(pattern),
            },
            EdgeRangeScope {
                edge_label: None,
                query_direction: None,
            },
        ),
        PlanOp::EdgeIndexScan {
            variable,
            property,
            value,
            cmp,
            ..
        } if *cmp == CmpOp::Eq => Ok(Some(match value {
            ScanValue::InList(elements) => edge_equal_union_anchor(
                store,
                graph_id,
                parameters,
                EdgeAnchorRequest {
                    variable: variable.as_ref(),
                    property: property.as_ref(),
                    bound: EdgeAnchorBound::Elements(elements),
                },
                EdgeRangeScope {
                    edge_label: None,
                    query_direction: None,
                },
            )?,
            single => edge_equal_anchor(
                store,
                graph_id,
                parameters,
                EdgeAnchorRequest {
                    variable: variable.as_ref(),
                    property: property.as_ref(),
                    bound: EdgeAnchorBound::Value(single),
                },
                EdgeRangeScope {
                    edge_label: None,
                    query_direction: None,
                },
            )?,
        })),
        PlanOp::EdgeIndexScan {
            variable,
            property,
            value,
            cmp,
            ..
        } if matches!(cmp, CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge) => edge_range_anchor(
            store,
            graph_id,
            parameters,
            EdgeRangeAnchorRequest {
                variable,
                property: property.as_ref(),
                value,
                cmp: *cmp,
            },
            EdgeRangeScope {
                edge_label: None,
                query_direction: None,
            },
        ),
        PlanOp::HashJoin { left, right, .. } => {
            if let Some(p) = extract_from_ops(left, parameters, store, graph_id)? {
                return Ok(Some(p));
            }
            extract_from_ops(right, parameters, store, graph_id)
        }
        PlanOp::CartesianProduct { left, right } => {
            if let Some(p) = extract_from_ops(left, parameters, store, graph_id)? {
                return Ok(Some(p));
            }
            extract_from_ops(right, parameters, store, graph_id)
        }
        PlanOp::OptionalMatch { sub_plan } => {
            extract_from_ops(sub_plan, parameters, store, graph_id)
        }
        PlanOp::InlineProcedureCall { sub_plan, .. } => {
            extract_from_ops(sub_plan.ops(), parameters, store, graph_id)
        }
        PlanOp::UseGraph {
            sub_plan: Some(sp), ..
        } => extract_from_ops(sp, parameters, store, graph_id),
        PlanOp::SetOperation { right, .. } => {
            extract_from_ops(right.ops(), parameters, store, graph_id)
        }
        _ => Ok(None),
    }
}

pub(crate) fn resolve_scan_value(
    value: &ScanValue,
    parameters: &BTreeMap<String, Value>,
) -> Result<Option<Vec<u8>>, RouterError> {
    let bytes = match value {
        ScanValue::Literal(v) => value_to_index_key_bytes(v).map_err(|_| {
            RouterError::InvalidArgument("seed filter value is not indexable".into())
        })?,
        ScanValue::Parameter(name) => {
            let v = parameters
                .get(name.strip_prefix('$').unwrap_or(name.as_ref()))
                .ok_or_else(|| RouterError::InvalidArgument("missing seed parameter".into()))?;
            value_to_index_key_bytes(v).map_err(|_| {
                RouterError::InvalidArgument("seed filter value is not indexable".into())
            })?
        }
        // Nested IN lists are not produced by the planner: an InList IndexScan is
        // expanded into per-element probes by `equal_union_anchor` before seed
        // resolution, so reaching this arm means a malformed plan.
        ScanValue::InList(_) => {
            return Err(RouterError::InvalidArgument(
                "IN-list scan values must be expanded into per-element probes".into(),
            ));
        }
        // A TextPrefix IndexScan is lowered into a Between prefix seed probe by
        // `prefix_anchor` before seed resolution; reaching this arm means a
        // malformed plan.
        ScanValue::TextPrefix(_) => {
            return Err(RouterError::InvalidArgument(
                "text-prefix scan values must be expanded into a Between range seed probe".into(),
            ));
        }
    };
    let Some(bytes) = bytes else {
        return Ok(None);
    };
    validate_index_value_key_bytes(&bytes).map_err(|_| {
        RouterError::InvalidArgument("index value key exceeds maximum encoded size".into())
    })?;
    Ok(Some(bytes))
}

/// Build the union-of-point-probes anchor for a leading equality `IndexScan`
/// whose bound is [`ScanValue::InList`].
///
/// Each element resolves independently; Null elements contribute no probe
/// because no posting can equal them, while unencodable or missing-parameter
/// elements fail closed through [`resolve_scan_value`]. An empty probe list is
/// kept: the union of nothing matches zero rows, which mirrors `v.prop IN []`
/// semantics.
fn equal_union_anchor(
    store: &RouterStore,
    graph_id: GraphId,
    params: &BTreeMap<String, Value>,
    variable: &Str,
    property: &Str,
    elements: &[ScanValue],
) -> Result<Option<IndexAnchor>, RouterError> {
    let property_id = store
        .lookup_property_id(graph_id, property.as_ref())
        .map_err(|_| RouterError::NotFound(format!("property {}", property.as_ref())))?
        .raw();
    let physical_index_id = indexed_catalog::active_vertex_physical_index(
        graph_id,
        None,
        PropertyId::from_raw(property_id),
    )?;
    let mut probes = Vec::with_capacity(elements.len());
    for element in elements {
        let Some(payload_bytes) = resolve_scan_value(element, params)? else {
            continue;
        };
        probes.push(SeedProbe {
            variable: variable.to_string(),
            property: property.to_string(),
            property_id,
            physical_index_id,
            payload_bytes,
        });
    }
    Ok(Some(IndexAnchor::EqualUnion {
        variable: variable.to_string(),
        probes,
    }))
}

/// Encode local vertex ids for one shard into `ExecutePlanArgs.seed_bindings_blob`.
///
/// Filters `hits` to `target_shard` only. When that shard has none, the relation has no rows: the
/// shard then runs the plan on nothing instead of scanning (ADR 0034).
pub fn seeds_for_local_shard(
    variable: &str,
    hits: &[PostingHit],
    target_shard: ShardId,
) -> Vec<u8> {
    let local_ids: Vec<u32> = hits
        .iter()
        .filter(|h| h.shard_id == target_shard)
        .map(|h| h.vertex_id)
        .collect();
    let wire = SeedBindingsWire::Relation(SeedRelationWire {
        entries: vec![SeedBindingEntry {
            variable: variable.to_string(),
            local_vertex_ids: local_ids,
            local_edge_postings: Vec::new(),
        }],
        rows: Vec::new(),
        complete_prefix_rows: false,
    });
    gleaph_graph_kernel::seed_wire::encode_seed_bindings(&wire)
}

/// Encode local edge postings for one shard into `ExecutePlanArgs.seed_bindings_blob`.
pub fn seeds_for_local_shard_edges(
    variable: &str,
    hits: &[EdgePostingHit],
    target_shard: ShardId,
) -> Vec<u8> {
    let local_postings: Vec<LocalEdgePosting> = hits
        .iter()
        .filter(|h| h.shard_id == target_shard)
        .map(|h| LocalEdgePosting {
            owner_vertex_id: h.owner_vertex_id,
            label_id: h.label_id,
            target: h.target,
            slot_index: h.slot_index,
        })
        .collect();
    let wire = SeedBindingsWire::Relation(SeedRelationWire {
        entries: vec![SeedBindingEntry {
            variable: variable.to_string(),
            local_vertex_ids: Vec::new(),
            local_edge_postings: local_postings,
        }],
        rows: Vec::new(),
        complete_prefix_rows: false,
    });
    gleaph_graph_kernel::seed_wire::encode_seed_bindings(&wire)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use gleaph_graph_kernel::entry::GraphId;
    use gleaph_graph_kernel::federation::ShardId;
    use gleaph_graph_kernel::index::PostingHit;
    use gleaph_graph_kernel::plan_exec::SeedBindingsWire;
    use leaph_gql::Value;
    use leaph_gql::ast::{CmpOp, Expr, ExprKind};
    use leaph_gql::types::LabelExpr;
    use leaph_gql_planner::NodeLabelRef;
    use leaph_gql_planner::PhysicalPlan;
    use leaph_gql_planner::plan::{IndexScanSpec, PlanOp, ScanValue};

    use gleaph_graph_kernel::index::EdgePostingHit;

    use super::{
        IndexAnchor, SeedAnchorSet, SeedProbe, SeedRangeBound, seeds_for_local_shard,
        seeds_for_local_shard_edges,
    };
    use crate::facade::store::RouterStore;
    use crate::planner_stats::RouterGraphStats;

    fn test_store_with_property(property: &str) -> (RouterStore, GraphId) {
        let (store, admin, graph_id) = crate::facade::store::catalog_test_support::setup();
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            admin,
            crate::facade::store::catalog_test_support::GRAPH,
            property,
        );
        crate::facade::store::catalog_test_support::register_active_vertex_index(
            &store, graph_id, 0, property,
        );
        (store, graph_id)
    }

    fn index_scan_plan(property: &str, value: Value) -> PhysicalPlan {
        PhysicalPlan::from_ops(vec![PlanOp::IndexScan {
            variable: Arc::from("u"),
            property: Arc::from(property),
            value: ScanValue::Literal(value),
            cmp: CmpOp::Eq,
            property_projection: None,
            ordered_by_sort: None,
        }])
    }

    #[test]
    fn index_anchor_from_plans_finds_index_intersection() {
        let (store, graph_id) = test_store_with_property("uid");
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            candid::Principal::from_slice(&[1; 29]),
            "tenant.main",
            "email",
        );
        crate::facade::store::catalog_test_support::register_active_vertex_index(
            &store, graph_id, 0, "email",
        );
        let plan = PhysicalPlan::from_ops(vec![PlanOp::IndexIntersection {
            variable: Arc::from("n"),
            scans: vec![
                IndexScanSpec {
                    property: Arc::from("uid"),
                    value: ScanValue::Literal(Value::Text("alice".into())),
                    cmp: CmpOp::Eq,
                },
                IndexScanSpec {
                    property: Arc::from("email"),
                    value: ScanValue::Literal(Value::Text("alice@example.com".into())),
                    cmp: CmpOp::Eq,
                },
            ],
            property_projection: None,
        }]);
        let anchor = IndexAnchor::from_plans(
            std::slice::from_ref(&plan),
            &BTreeMap::new(),
            &store,
            graph_id,
        )
        .expect("anchor")
        .expect("intersection anchor");
        assert_eq!(anchor.variable(), "n");
        let IndexAnchor::Intersection { specs, .. } = anchor else {
            panic!("expected intersection anchor");
        };
        assert_eq!(specs.len(), 2);
        assert_eq!(specs[0].property_id, 1);
        assert_eq!(specs[1].property_id, 2);
        assert!(!specs[0].value.is_empty());
        assert!(!specs[1].value.is_empty());
        assert!(
            SeedProbe::from_plans(
                std::slice::from_ref(&plan),
                &BTreeMap::new(),
                &store,
                graph_id
            )
            .expect("probe")
            .is_none()
        );
    }

    #[test]
    fn seed_probe_from_plans_finds_equality_index_scan() {
        let (store, graph_id) = test_store_with_property("uid");
        let plan = index_scan_plan("uid", Value::Text("alice".into()));
        let mut params = BTreeMap::new();
        let probe = SeedProbe::from_plans(std::slice::from_ref(&plan), &params, &store, graph_id)
            .expect("probe")
            .expect("some probe");
        assert_eq!(probe.variable, "u");
        assert_eq!(probe.property, "uid");
        assert_eq!(probe.property_id, 1);
        assert!(!probe.payload_bytes.is_empty());

        params.insert("x".into(), Value::Text("alice".into()));
        let plan = PhysicalPlan::from_ops(vec![PlanOp::IndexScan {
            variable: Arc::from("u"),
            property: Arc::from("uid"),
            value: ScanValue::Parameter(Arc::from("$x")),
            cmp: CmpOp::Eq,
            property_projection: None,
            ordered_by_sort: None,
        }]);
        let probe = SeedProbe::from_plans(std::slice::from_ref(&plan), &params, &store, graph_id)
            .expect("probe")
            .expect("parameter probe");
        assert!(!probe.payload_bytes.is_empty());
    }

    #[test]
    fn index_anchor_from_plans_finds_multi_label_intersection() {
        let (store, admin, graph_id) = crate::facade::store::catalog_test_support::setup();
        store
            .admin_intern_vertex_label(
                admin,
                crate::facade::store::catalog_test_support::GRAPH,
                "Person",
            )
            .expect("intern Person");
        store
            .admin_intern_vertex_label(
                admin,
                crate::facade::store::catalog_test_support::GRAPH,
                "Employee",
            )
            .expect("intern Employee");
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::NodeScan {
                variable: Arc::from("n"),
                label: Some(NodeLabelRef::from("Person")),
                property_projection: None,
            },
            PlanOp::PropertyFilter {
                predicates: vec![Expr::new(ExprKind::IsLabeled {
                    expr: Box::new(Expr::var("n")),
                    label: LabelExpr::Name("Employee".into()),
                    negated: false,
                })],
                stage: 0,
            },
        ]);
        let anchor = IndexAnchor::from_plans(
            std::slice::from_ref(&plan),
            &BTreeMap::new(),
            &store,
            graph_id,
        )
        .expect("anchor")
        .expect("label intersection");
        let IndexAnchor::LabelIntersection {
            vertex_label_ids, ..
        } = anchor
        else {
            panic!("expected label intersection anchor");
        };
        assert_eq!(vertex_label_ids, vec![1, 2]);
    }

    #[test]
    fn seed_anchor_set_finds_label_and_index_scan_prefix() {
        let (store, admin, graph_id) = crate::facade::store::catalog_test_support::setup();
        store
            .admin_intern_vertex_label(
                admin,
                crate::facade::store::catalog_test_support::GRAPH,
                "Person",
            )
            .expect("intern Person");
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            admin,
            crate::facade::store::catalog_test_support::GRAPH,
            "region",
        );
        crate::facade::store::catalog_test_support::register_active_vertex_index(
            &store, graph_id, 0, "region",
        );
        let stats = RouterGraphStats::test_vertex_indexed(graph_id, &store, &["region"]);
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::NodeScan {
                variable: Arc::from("n"),
                label: Some(NodeLabelRef::from("Person")),
                property_projection: None,
            },
            PlanOp::IndexScan {
                variable: Arc::from("n"),
                property: Arc::from("region"),
                value: ScanValue::Literal(Value::Text("US".into())),
                cmp: CmpOp::Eq,
                property_projection: None,
                ordered_by_sort: None,
            },
            PlanOp::Project {
                columns: vec![],
                distinct: false,
            },
        ]);
        let set = SeedAnchorSet::from_plans(
            std::slice::from_ref(&plan),
            &BTreeMap::new(),
            &store,
            &stats,
        )
        .expect("anchors")
        .expect("compound anchors");
        assert_eq!(set.variable(), "n");
        assert_eq!(set.anchors().len(), 2);
        assert!(set.anchors().iter().any(|anchor| {
            matches!(
                anchor,
                IndexAnchor::Label {
                    vertex_label_id: 1,
                    ..
                }
            )
        }));
        assert!(
            set.anchors()
                .iter()
                .any(|anchor| matches!(anchor, IndexAnchor::Equal(_)))
        );
    }

    #[test]
    fn inlist_index_scan_extracts_equal_union_anchor_with_per_element_probes() {
        let (store, admin, graph_id) = crate::facade::store::catalog_test_support::setup();
        store
            .admin_intern_vertex_label(
                admin,
                crate::facade::store::catalog_test_support::GRAPH,
                "Person",
            )
            .expect("intern Person");
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            admin,
            crate::facade::store::catalog_test_support::GRAPH,
            "region",
        );
        crate::facade::store::catalog_test_support::register_active_vertex_index(
            &store, graph_id, 0, "region",
        );
        let stats = RouterGraphStats::test_vertex_indexed(graph_id, &store, &["region"]);
        let plan = PhysicalPlan::from_ops(vec![PlanOp::IndexScan {
            variable: Arc::from("n"),
            property: Arc::from("region"),
            value: ScanValue::InList(vec![
                ScanValue::Literal(Value::Text("US".into())),
                // A Null can never satisfy equality: no probe for it.
                ScanValue::Literal(Value::Null),
                ScanValue::Parameter(Arc::from("$rest")),
            ]),
            cmp: CmpOp::Eq,
            property_projection: None,
            ordered_by_sort: None,
        }]);
        let mut params = BTreeMap::new();
        params.insert("rest".to_string(), Value::Text("EU".into()));

        let set = SeedAnchorSet::from_plans(std::slice::from_ref(&plan), &params, &store, &stats)
            .expect("anchors")
            .expect("seed anchors");

        let Some(IndexAnchor::EqualUnion { variable, probes }) = set
            .anchors()
            .iter()
            .find(|anchor| matches!(anchor, IndexAnchor::EqualUnion { .. }))
        else {
            panic!("expected EqualUnion anchor, got: {:?}", set.anchors());
        };
        assert_eq!(variable, "n");
        assert_eq!(probes.len(), 2, "Null contributes no probe");
        let us = leaph_gql::value_to_index_key_bytes(&Value::Text("US".into()))
            .expect("encode US")
            .expect("US bytes");
        let eu = leaph_gql::value_to_index_key_bytes(&Value::Text("EU".into()))
            .expect("encode EU")
            .expect("EU bytes");
        assert!(probes.iter().any(|probe| probe.payload_bytes == us));
        assert!(probes.iter().any(|probe| probe.payload_bytes == eu));
        assert!(probes.iter().all(|probe| probe.property == "region"));
    }

    /// Catalog fixture registering an active vertex index over `name`.
    fn prefix_seed_setup() -> (RouterStore, GraphId) {
        let (store, admin, graph_id) = crate::facade::store::catalog_test_support::setup();
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            admin,
            crate::facade::store::catalog_test_support::GRAPH,
            "name",
        );
        crate::facade::store::catalog_test_support::register_active_vertex_index(
            &store, graph_id, 0, "name",
        );
        (store, graph_id)
    }

    #[test]
    fn prefix_index_scan_extracts_prefix_anchor_single_op() {
        let (store, graph_id) = prefix_seed_setup();
        let stats = RouterGraphStats::test_vertex_indexed(graph_id, &store, &["name"]);
        let plan = PhysicalPlan::from_ops(vec![PlanOp::IndexScan {
            variable: Arc::from("n"),
            property: Arc::from("name"),
            value: ScanValue::TextPrefix(Box::new(ScanValue::Literal(Value::Text("Str".into())))),
            cmp: CmpOp::Eq,
            property_projection: None,
            ordered_by_sort: None,
        }]);

        let set = SeedAnchorSet::from_plans(
            std::slice::from_ref(&plan),
            &BTreeMap::new(),
            &store,
            &stats,
        )
        .expect("anchors")
        .expect("seed anchors");
        let Some(IndexAnchor::Prefix(probe)) = set
            .anchors()
            .iter()
            .find(|anchor| matches!(anchor, IndexAnchor::Prefix(_)))
        else {
            panic!("expected Prefix anchor, got: {:?}", set.anchors());
        };
        assert_eq!(probe.variable, "n");
        assert_eq!(probe.property, "name");
        // The probe carries the fully encoded pattern key including terminator.
        assert_eq!(
            probe.pattern_bytes,
            leaph_gql::value_to_index_key_bytes(&Value::Text("Str".into()))
                .unwrap()
                .unwrap()
        );
    }

    #[test]
    fn prefix_index_scan_extracts_prefix_anchor_with_trailing_residual_ops() {
        // The planner keeps the STARTS WITH predicate in a residual PropertyFilter
        // after the leading scan; seed extraction must still find the anchor.
        let (store, graph_id) = prefix_seed_setup();
        let stats = RouterGraphStats::test_vertex_indexed(graph_id, &store, &["name"]);
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::IndexScan {
                variable: Arc::from("n"),
                property: Arc::from("name"),
                value: ScanValue::TextPrefix(Box::new(ScanValue::Parameter(Arc::from("$pre")))),
                cmp: CmpOp::Eq,
                property_projection: None,
                ordered_by_sort: None,
            },
            PlanOp::PropertyFilter {
                predicates: vec![Expr::var("n")],
                stage: 0,
            },
            PlanOp::Project {
                columns: vec![],
                distinct: false,
            },
        ]);
        let mut params = BTreeMap::new();
        params.insert("pre".to_string(), Value::Text("StrPred".into()));

        let set = SeedAnchorSet::from_plans(std::slice::from_ref(&plan), &params, &store, &stats)
            .expect("anchors")
            .expect("seed anchors");
        assert!(
            set.anchors().iter().any(
                |anchor| matches!(anchor, IndexAnchor::Prefix(probe) if probe.variable == "n")
            ),
            "expected Prefix anchor behind residual ops, got: {:?}",
            set.anchors()
        );
    }

    #[test]
    fn prefix_index_scan_null_pattern_extracts_no_anchor() {
        let (store, graph_id) = prefix_seed_setup();
        let stats = RouterGraphStats::test_vertex_indexed(graph_id, &store, &["name"]);
        let plan = PhysicalPlan::from_ops(vec![PlanOp::IndexScan {
            variable: Arc::from("n"),
            property: Arc::from("name"),
            value: ScanValue::TextPrefix(Box::new(ScanValue::Literal(Value::Null))),
            cmp: CmpOp::Eq,
            property_projection: None,
            ordered_by_sort: None,
        }]);

        let set = SeedAnchorSet::from_plans(
            std::slice::from_ref(&plan),
            &BTreeMap::new(),
            &store,
            &stats,
        )
        .expect("anchors");
        assert!(
            set.is_none(),
            "a Null pattern seeds no rows and must not produce an anchor"
        );
    }

    #[test]
    fn resolve_scan_value_rejects_raw_text_prefix() {
        let err = super::resolve_scan_value(
            &ScanValue::TextPrefix(Box::new(ScanValue::Literal(Value::Text("x".into())))),
            &BTreeMap::new(),
        )
        .expect_err("raw text-prefix bound must be rejected");
        assert!(err.to_string().contains("text-prefix"));
    }

    #[test]
    fn inlist_index_scan_with_trailing_ops_extracts_equal_union() {
        // Regression: the multi-op equality arm used to pass InList bounds straight
        // to `equal_anchor`, whose raw-bound rejection failed the whole extraction
        // even though the single-op path expanded them into EqualUnion probes.
        let (store, admin, graph_id) = crate::facade::store::catalog_test_support::setup();
        store
            .admin_intern_vertex_label(
                admin,
                crate::facade::store::catalog_test_support::GRAPH,
                "Person",
            )
            .expect("intern Person");
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            admin,
            crate::facade::store::catalog_test_support::GRAPH,
            "region",
        );
        crate::facade::store::catalog_test_support::register_active_vertex_index(
            &store, graph_id, 0, "region",
        );
        let stats = RouterGraphStats::test_vertex_indexed(graph_id, &store, &["region"]);
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::IndexScan {
                variable: Arc::from("n"),
                property: Arc::from("region"),
                value: ScanValue::InList(vec![ScanValue::Literal(Value::Text("US".into()))]),
                cmp: CmpOp::Eq,
                property_projection: None,
                ordered_by_sort: None,
            },
            PlanOp::PropertyFilter {
                predicates: vec![Expr::var("n")],
                stage: 0,
            },
            PlanOp::Project {
                columns: vec![],
                distinct: false,
            },
        ]);

        let set = SeedAnchorSet::from_plans(
            std::slice::from_ref(&plan),
            &BTreeMap::new(),
            &store,
            &stats,
        )
        .expect("extraction must not fail on trailing residual ops")
        .expect("seed anchors");
        assert!(
            set.anchors()
                .iter()
                .any(|anchor| matches!(anchor, IndexAnchor::EqualUnion { .. })),
            "InList with trailing ops must extract EqualUnion, got: {:?}",
            set.anchors()
        );
    }

    #[test]
    fn seed_anchor_set_extracts_multi_variable_anchors_from_cartesian_product() {
        let (store, admin, graph_id) = crate::facade::store::catalog_test_support::setup();
        store
            .admin_intern_vertex_label(
                admin,
                crate::facade::store::catalog_test_support::GRAPH,
                "Post",
            )
            .expect("intern Post");
        store
            .admin_intern_vertex_label(
                admin,
                crate::facade::store::catalog_test_support::GRAPH,
                "Topic",
            )
            .expect("intern Topic");
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            admin,
            crate::facade::store::catalog_test_support::GRAPH,
            "demo_id",
        );
        crate::facade::store::catalog_test_support::register_active_vertex_index(
            &store, graph_id, 0, "demo_id",
        );
        let stats = RouterGraphStats::test_vertex_indexed(graph_id, &store, &["demo_id"]);
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::CartesianProduct {
                left: vec![PlanOp::IndexScan {
                    variable: Arc::from("a"),
                    property: Arc::from("demo_id"),
                    value: ScanValue::Literal(Value::Text("post-demo".into())),
                    cmp: CmpOp::Eq,
                    property_projection: None,
                    ordered_by_sort: None,
                }],
                right: vec![PlanOp::IndexScan {
                    variable: Arc::from("b"),
                    property: Arc::from("demo_id"),
                    value: ScanValue::Literal(Value::Text("topic-gql".into())),
                    cmp: CmpOp::Eq,
                    property_projection: None,
                    ordered_by_sort: None,
                }],
            },
            PlanOp::Project {
                columns: vec![],
                distinct: false,
            },
        ]);
        let set = SeedAnchorSet::from_plans(
            std::slice::from_ref(&plan),
            &BTreeMap::new(),
            &store,
            &stats,
        )
        .expect("anchors")
        .expect("cartesian anchors");
        let vars: Vec<&str> = set.variables.iter().map(|v| v.variable.as_str()).collect();
        assert_eq!(vars, vec!["a", "b"]);
    }

    /// `MATCH (a {demo_id: ...}) MATCH (f:Post)` planned with the index-anchored arm first or
    /// second. Shared by the leading-index-then-labels tests.
    fn index_then_label_plan(index_first: bool) -> PhysicalPlan {
        let index_arm = vec![PlanOp::IndexScan {
            variable: Arc::from("a"),
            property: Arc::from("demo_id"),
            value: ScanValue::Literal(Value::Text("post-demo".into())),
            cmp: CmpOp::Eq,
            property_projection: None,
            ordered_by_sort: None,
        }];
        let label_arm = vec![PlanOp::NodeScan {
            variable: Arc::from("f"),
            label: Some(NodeLabelRef::from("Post")),
            property_projection: None,
        }];
        let (left, right) = if index_first {
            (index_arm, label_arm)
        } else {
            (label_arm, index_arm)
        };
        PhysicalPlan::from_ops(vec![
            PlanOp::CartesianProduct { left, right },
            PlanOp::Project {
                columns: vec![],
                distinct: false,
            },
        ])
    }

    fn index_then_label_catalog(shards: &[ShardId]) -> (RouterStore, RouterGraphStats) {
        let (store, admin, graph_id) = crate::facade::store::catalog_test_support::setup();
        for (ordinal, shard_id) in shards.iter().enumerate() {
            // The shared helper registers every shard under one canister principal, which only
            // fits a single shard; give each shard its own graph and index canister.
            let ordinal = u8::try_from(ordinal).expect("few test shards");
            futures::executor::block_on(store.admin_register_shard(
                admin,
                crate::types::AdminRegisterShardArgs {
                    shard_id: *shard_id,
                    graph_canister: candid::Principal::from_slice(&[1, ordinal]),
                    logical_graph_name: crate::facade::store::catalog_test_support::GRAPH.into(),
                },
            ))
            .expect("register shard");
            futures::executor::block_on(store.admin_attach_index_shard(
                admin,
                crate::types::AdminAttachIndexShardArgs {
                    logical_graph_name: crate::facade::store::catalog_test_support::GRAPH.into(),
                    shard_id: *shard_id,
                    index_canister: candid::Principal::from_slice(&[2, ordinal]),
                },
            ))
            .expect("attach index");
        }
        store
            .admin_intern_vertex_label(
                admin,
                crate::facade::store::catalog_test_support::GRAPH,
                "Post",
            )
            .expect("intern Post");
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            admin,
            crate::facade::store::catalog_test_support::GRAPH,
            "demo_id",
        );
        crate::facade::store::catalog_test_support::register_active_vertex_index(
            &store, graph_id, 0, "demo_id",
        );
        let stats = RouterGraphStats::test_vertex_indexed(graph_id, &store, &["demo_id"]);
        (store, stats)
    }

    #[test]
    fn leading_index_then_label_prefix_seeds_only_the_index_variable_on_one_shard() {
        let (store, stats) = index_then_label_catalog(&[ShardId::new(0)]);
        let plan = index_then_label_plan(true);
        let set = SeedAnchorSet::from_plans(
            std::slice::from_ref(&plan),
            &BTreeMap::new(),
            &store,
            &stats,
        )
        .expect("anchors")
        .expect("the leading index variable is seeded");
        let vars: Vec<&str> = set.variables.iter().map(|v| v.variable.as_str()).collect();
        assert_eq!(
            vars,
            vec!["a"],
            "the label-only variable is scanned on the shard"
        );
        assert!(matches!(set.anchors(), [IndexAnchor::Equal(_)]));
    }

    #[test]
    fn leading_index_then_label_prefix_stays_unseeded_across_shards() {
        let (store, stats) = index_then_label_catalog(&[ShardId::new(0), ShardId::new(1)]);
        let plan = index_then_label_plan(true);
        assert!(
            SeedAnchorSet::from_plans(
                std::slice::from_ref(&plan),
                &BTreeMap::new(),
                &store,
                &stats
            )
            .expect("anchors")
            .is_none(),
            "a seeded vertex lives on one shard; the other shards could not join it"
        );
    }

    #[test]
    fn label_then_index_prefix_stays_unseeded() {
        let (store, stats) = index_then_label_catalog(&[ShardId::new(0)]);
        let plan = index_then_label_plan(false);
        assert!(
            SeedAnchorSet::from_plans(
                std::slice::from_ref(&plan),
                &BTreeMap::new(),
                &store,
                &stats
            )
            .expect("anchors")
            .is_none(),
            "a later index anchor must never be left unserved on the shard"
        );
    }

    #[test]
    fn index_anchor_from_plans_finds_labeled_node_scan() {
        let (store, admin, graph_id) = crate::facade::store::catalog_test_support::setup();
        store
            .admin_intern_vertex_label(
                admin,
                crate::facade::store::catalog_test_support::GRAPH,
                "Person",
            )
            .expect("intern Person");
        let plan = PhysicalPlan::from_ops(vec![PlanOp::NodeScan {
            variable: Arc::from("n"),
            label: Some(NodeLabelRef::from("Person")),
            property_projection: None,
        }]);
        let anchor = IndexAnchor::from_plans(
            std::slice::from_ref(&plan),
            &BTreeMap::new(),
            &store,
            graph_id,
        )
        .expect("anchor")
        .expect("label anchor");
        assert_eq!(anchor.variable(), "n");
        let IndexAnchor::Label {
            vertex_label_id, ..
        } = anchor
        else {
            panic!("expected label anchor");
        };
        assert_eq!(vertex_label_id, 1);
    }

    #[test]
    fn seeds_for_local_shard_encodes_matching_vertices_only() {
        let hits = vec![
            PostingHit {
                shard_id: ShardId::new(0),
                vertex_id: 10,
            },
            PostingHit {
                shard_id: ShardId::new(1),
                vertex_id: 20,
            },
            PostingHit {
                shard_id: ShardId::new(0),
                vertex_id: 11,
            },
        ];
        let blob = seeds_for_local_shard("u", &hits, ShardId::new(0));
        let wire: SeedBindingsWire =
            gleaph_graph_kernel::seed_wire::decode_seed_bindings(&blob).expect("decode");
        let roundtrip = gleaph_graph_kernel::seed_wire::decode_seed_bindings(
            &gleaph_graph_kernel::seed_wire::encode_seed_bindings(&wire),
        )
        .expect("roundtrip");
        assert_eq!(wire, roundtrip);
        let SeedBindingsWire::Relation(relation) = wire else {
            panic!("expected a seed relation");
        };
        assert_eq!(relation.entries.len(), 1);
        assert_eq!(relation.entries[0].variable, "u");
        assert_eq!(relation.entries[0].local_vertex_ids, vec![10, 11]);
        let blob = seeds_for_local_shard("u", &hits, ShardId::new(99));
        let SeedBindingsWire::Relation(relation) =
            gleaph_graph_kernel::seed_wire::decode_seed_bindings(&blob).expect("decode")
        else {
            panic!("expected a seed relation");
        };
        assert_eq!(relation.entries.len(), 1);
        assert_eq!(relation.entries[0].local_vertex_ids, Vec::<u32>::new());
    }

    #[test]
    fn edge_index_scan_anchor_resolves_label_and_encodes_edge_seeds() {
        use leaph_gql::types::EdgeDirection;
        use leaph_gql_planner::plan::EdgeLabelRef;

        let (store, admin, graph_id) = crate::facade::store::catalog_test_support::setup();
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            admin,
            crate::facade::store::catalog_test_support::GRAPH,
            "weight",
        );
        store
            .admin_intern_edge_label(
                admin,
                crate::facade::store::catalog_test_support::GRAPH,
                "KNOWS",
            )
            .expect("intern edge label");
        crate::facade::store::catalog_test_support::register_active_edge_index(
            &store, graph_id, "KNOWS", "weight",
        );
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::EdgeIndexScan {
                variable: Arc::from("e"),
                property: Arc::from("weight"),
                value: ScanValue::Literal(Value::Int64(5)),
                cmp: CmpOp::Eq,
                property_projection: None,
            },
            PlanOp::EdgeBindEndpoints {
                edge: Arc::from("e"),
                near: Arc::from("a"),
                far: Arc::from("b"),
                direction: EdgeDirection::PointingRight,
                label: Some(EdgeLabelRef::from("KNOWS")),
                near_property_projection: None,
                far_property_projection: None,
                hop_aux_binding: None,
            },
        ]);
        let anchor = IndexAnchor::from_plans(
            std::slice::from_ref(&plan),
            &BTreeMap::new(),
            &store,
            graph_id,
        )
        .expect("anchor")
        .expect("edge anchor");
        let IndexAnchor::EdgeEqual(probe) = anchor else {
            panic!("expected EdgeEqual anchor");
        };
        assert_eq!(probe.variable, "e");
        assert_eq!(probe.wire_label_ids, vec![0x8001]);

        let hits = vec![
            EdgePostingHit {
                shard_id: ShardId::new(0),
                owner_vertex_id: 3,
                label_id: 0x8001,
                target: 0,
                slot_index: 2,
            },
            EdgePostingHit {
                shard_id: ShardId::new(1),
                owner_vertex_id: 9,
                label_id: 0x8001,
                target: 0,
                slot_index: 0,
            },
        ];
        let blob = seeds_for_local_shard_edges("e", &hits, ShardId::new(0));
        let SeedBindingsWire::Relation(wire) =
            gleaph_graph_kernel::seed_wire::decode_seed_bindings(&blob).expect("decode")
        else {
            panic!("expected a seed relation");
        };
        assert_eq!(wire.entries[0].local_edge_postings.len(), 1);
        assert_eq!(wire.entries[0].local_edge_postings[0].owner_vertex_id, 3);
        assert_eq!(wire.entries[0].local_edge_postings[0].slot_index, 2);
    }

    #[test]
    fn edge_inlist_index_scan_extracts_edge_equal_union_with_per_element_probes() {
        use leaph_gql::types::EdgeDirection;
        use leaph_gql_planner::plan::EdgeLabelRef;

        let (store, admin, graph_id) = crate::facade::store::catalog_test_support::setup();
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            admin,
            crate::facade::store::catalog_test_support::GRAPH,
            "weight",
        );
        store
            .admin_intern_edge_label(
                admin,
                crate::facade::store::catalog_test_support::GRAPH,
                "KNOWS",
            )
            .expect("intern edge label");
        crate::facade::store::catalog_test_support::register_active_edge_index(
            &store, graph_id, "KNOWS", "weight",
        );
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::EdgeIndexScan {
                variable: Arc::from("e"),
                property: Arc::from("weight"),
                value: ScanValue::InList(vec![
                    ScanValue::Literal(Value::Int64(5)),
                    // A Null can never satisfy equality: no probe for it.
                    ScanValue::Literal(Value::Null),
                    ScanValue::Parameter(Arc::from("$rest")),
                ]),
                cmp: CmpOp::Eq,
                property_projection: None,
            },
            PlanOp::EdgeBindEndpoints {
                edge: Arc::from("e"),
                near: Arc::from("a"),
                far: Arc::from("b"),
                direction: EdgeDirection::PointingRight,
                label: Some(EdgeLabelRef::from("KNOWS")),
                near_property_projection: None,
                far_property_projection: None,
                hop_aux_binding: None,
            },
        ]);
        let mut params = BTreeMap::new();
        params.insert("rest".to_string(), Value::Int64(9));

        let anchor =
            IndexAnchor::from_plans(std::slice::from_ref(&plan), &params, &store, graph_id)
                .expect("anchor")
                .expect("edge equal union anchor");
        let IndexAnchor::EdgeEqualUnion { variable, probes } = anchor else {
            panic!("expected EdgeEqualUnion anchor, got {anchor:?}");
        };
        assert_eq!(variable, "e");
        assert_eq!(probes.len(), 2, "Null contributes no probe");
        let five = leaph_gql::value_to_index_key_bytes(&Value::Int64(5))
            .expect("encode 5")
            .expect("5 bytes");
        let nine = leaph_gql::value_to_index_key_bytes(&Value::Int64(9))
            .expect("encode 9")
            .expect("9 bytes");
        assert!(probes.iter().any(|probe| probe.payload_bytes == five));
        assert!(probes.iter().any(|probe| probe.payload_bytes == nine));
        assert!(probes.iter().all(|probe| probe.property == "weight"));
        // Every element keeps the ADR 0012 wire-label subset of the query label.
        assert!(
            probes
                .iter()
                .all(|probe| probe.wire_label_ids == vec![0x8001])
        );
    }

    #[test]
    fn resolve_scan_value_rejects_oversized_index_key() {
        use gleaph_graph_kernel::index::MAX_INDEX_VALUE_KEY_BYTES;

        let oversized = Value::Bytes(vec![1u8; MAX_INDEX_VALUE_KEY_BYTES - 2]);
        let err = super::resolve_scan_value(&ScanValue::Literal(oversized), &BTreeMap::new())
            .expect_err("oversized key");
        assert!(
            err.to_string()
                .contains("index value key exceeds maximum encoded size")
        );
    }

    #[test]
    fn edge_range_scan_anchor_lowers_one_sided_bound_with_wire_labels() {
        use leaph_gql::types::EdgeDirection;
        use leaph_gql_planner::plan::EdgeLabelRef;

        let (store, admin, graph_id) = crate::facade::store::catalog_test_support::setup();
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            admin,
            crate::facade::store::catalog_test_support::GRAPH,
            "weight",
        );
        store
            .admin_intern_edge_label(
                admin,
                crate::facade::store::catalog_test_support::GRAPH,
                "KNOWS",
            )
            .expect("intern edge label");
        crate::facade::store::catalog_test_support::register_active_edge_index(
            &store, graph_id, "KNOWS", "weight",
        );
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::EdgeIndexScan {
                variable: Arc::from("e"),
                property: Arc::from("weight"),
                value: ScanValue::Literal(Value::Int64(3)),
                cmp: CmpOp::Gt,
                property_projection: None,
            },
            PlanOp::EdgeBindEndpoints {
                edge: Arc::from("e"),
                near: Arc::from("a"),
                far: Arc::from("b"),
                direction: EdgeDirection::PointingRight,
                label: Some(EdgeLabelRef::from("KNOWS")),
                near_property_projection: None,
                far_property_projection: None,
                hop_aux_binding: None,
            },
        ]);
        let anchor = IndexAnchor::from_plans(
            std::slice::from_ref(&plan),
            &BTreeMap::new(),
            &store,
            graph_id,
        )
        .expect("anchor")
        .expect("edge range anchor");
        let IndexAnchor::EdgeRange(probe) = anchor else {
            panic!("expected EdgeRange anchor");
        };
        assert_eq!(probe.variable, "e");
        assert_eq!(probe.property_id, 1);
        assert_eq!(probe.bound, SeedRangeBound::Gt);
        assert_eq!(
            probe.bound_bytes,
            leaph_gql::value_to_index_key_bytes(&Value::Int64(3))
                .unwrap()
                .unwrap()
        );
        // The bound must realize a domain-clamped interval; otherwise the anchor is invalid.
        assert!(
            leaph_gql::value_index_key::range_bounds_for_encoded_key(
                &probe.bound_bytes,
                probe.bound.to_cmp(),
            )
            .is_ok()
        );
        assert_eq!(probe.wire_label_ids, vec![0x8001]);
    }

    /// Edge twin of the vertex prefix anchor: a leading `EdgeIndexScan{TextPrefix}`
    /// extracts an `EdgePrefix` probe carrying the stored pattern key and the ADR 0012
    /// wire-label subset. Null or non-TEXT resolved patterns seed no anchor.
    #[test]
    fn edge_prefix_scan_extracts_edge_prefix_anchor_with_wire_labels() {
        use leaph_gql::types::EdgeDirection;
        use leaph_gql_planner::plan::EdgeLabelRef;

        let (store, admin, graph_id) = crate::facade::store::catalog_test_support::setup();
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            admin,
            crate::facade::store::catalog_test_support::GRAPH,
            "name",
        );
        store
            .admin_intern_edge_label(
                admin,
                crate::facade::store::catalog_test_support::GRAPH,
                "KNOWS",
            )
            .expect("intern edge label");
        crate::facade::store::catalog_test_support::register_active_edge_index(
            &store, graph_id, "KNOWS", "name",
        );
        let prefix_plan = |pattern: ScanValue| {
            PhysicalPlan::from_ops(vec![
                PlanOp::EdgeIndexScan {
                    variable: Arc::from("e"),
                    property: Arc::from("name"),
                    value: pattern,
                    cmp: CmpOp::Eq,
                    property_projection: None,
                },
                PlanOp::EdgeBindEndpoints {
                    edge: Arc::from("e"),
                    near: Arc::from("a"),
                    far: Arc::from("b"),
                    direction: EdgeDirection::PointingRight,
                    label: Some(EdgeLabelRef::from("KNOWS")),
                    near_property_projection: None,
                    far_property_projection: None,
                    hop_aux_binding: None,
                },
            ])
        };

        let anchor = IndexAnchor::from_plans(
            std::slice::from_ref(&prefix_plan(ScanValue::TextPrefix(Box::new(
                ScanValue::Literal(Value::Text("Str".into())),
            )))),
            &BTreeMap::new(),
            &store,
            graph_id,
        )
        .expect("anchor")
        .expect("edge prefix anchor");
        let IndexAnchor::EdgePrefix(probe) = anchor else {
            panic!("expected EdgePrefix anchor");
        };
        assert_eq!(probe.variable, "e");
        assert_eq!(probe.property_id, 1);
        assert_eq!(
            probe.pattern_bytes,
            leaph_gql::value_to_index_key_bytes(&Value::Text("Str".into()))
                .unwrap()
                .unwrap(),
            "the probe carries the stored TEXT key including its terminator"
        );
        // The interval derived at collection time must realize the encoded prefix bounds.
        let (low, high) = leaph_gql::value_index_key::text_prefix_range_bounds_for_encoded_key(
            &probe.pattern_bytes,
        )
        .expect("encoded prefix interval");
        assert_eq!(low, vec![6, b'S', b't', b'r']);
        assert_eq!(high, vec![6, b'S', b't', b'r', 0xFF]);
        assert_eq!(probe.wire_label_ids, vec![0x8001]);

        // A Null pattern matches nothing under three-valued logic: no seed.
        let null_anchor = IndexAnchor::from_plans(
            std::slice::from_ref(&prefix_plan(ScanValue::TextPrefix(Box::new(
                ScanValue::Literal(Value::Null),
            )))),
            &BTreeMap::new(),
            &store,
            graph_id,
        )
        .expect("anchor");
        assert!(
            null_anchor.is_none(),
            "Null pattern must not produce an EdgePrefix seed"
        );
    }

    /// Interns the nested leaf path plus its top-level ancestor (the real DDL order,
    /// ADR 0073) and registers an immediate-Active vertex index on the leaf.
    fn test_store_with_nested_leaf() -> (RouterStore, GraphId) {
        let (store, admin, graph_id) = crate::facade::store::catalog_test_support::setup();
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            admin,
            crate::facade::store::catalog_test_support::GRAPH,
            "stats",
        );
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            admin,
            crate::facade::store::catalog_test_support::GRAPH,
            "stats.score",
        );
        crate::facade::store::catalog_test_support::register_active_vertex_index(
            &store,
            graph_id,
            0,
            "stats.score",
        );
        (store, graph_id)
    }

    #[test]
    fn vertex_equality_anchor_resolves_nested_leaf_property() {
        let (store, graph_id) = test_store_with_nested_leaf();
        let plan = index_scan_plan("stats.score", Value::Int64(3));
        let probe = SeedProbe::from_plans(
            std::slice::from_ref(&plan),
            &BTreeMap::new(),
            &store,
            graph_id,
        )
        .expect("probe")
        .expect("nested leaf equality probe");
        assert_eq!(probe.variable, "u");
        assert_eq!(probe.property, "stats.score");
        assert!(!probe.payload_bytes.is_empty());
    }

    #[test]
    fn vertex_range_anchor_resolves_nested_leaf_property() {
        let (store, graph_id) = test_store_with_nested_leaf();
        let plan = PhysicalPlan::from_ops(vec![PlanOp::IndexScan {
            variable: Arc::from("u"),
            property: Arc::from("stats.score"),
            value: ScanValue::Literal(Value::Int64(18)),
            cmp: CmpOp::Ge,
            property_projection: None,
            ordered_by_sort: None,
        }]);
        let anchor = IndexAnchor::from_plans(
            std::slice::from_ref(&plan),
            &BTreeMap::new(),
            &store,
            graph_id,
        )
        .expect("anchor")
        .expect("nested leaf range anchor");
        let IndexAnchor::Range(probe) = anchor else {
            panic!("expected Range anchor, got {anchor:?}");
        };
        assert_eq!(probe.variable, "u");
        assert_eq!(probe.property, "stats.score");
        assert_eq!(probe.bound, SeedRangeBound::Ge);
        assert_eq!(
            probe.bound_bytes,
            leaph_gql::value_to_index_key_bytes(&Value::Int64(18))
                .unwrap()
                .unwrap()
        );
    }

    #[test]
    fn edge_range_scan_anchor_skips_unsupported_comparison_domain() {
        use leaph_gql::types::EdgeDirection;
        use leaph_gql_planner::plan::EdgeLabelRef;

        let (store, admin, graph_id) = crate::facade::store::catalog_test_support::setup();
        crate::facade::store::catalog_test_support::intern_property(
            &store,
            admin,
            crate::facade::store::catalog_test_support::GRAPH,
            "flag",
        );
        store
            .admin_intern_edge_label(
                admin,
                crate::facade::store::catalog_test_support::GRAPH,
                "KNOWS",
            )
            .expect("intern edge label");
        crate::facade::store::catalog_test_support::register_active_edge_index(
            &store, graph_id, "KNOWS", "flag",
        );
        // Bool cannot form a domain-clamped interval: no seed anchor may be produced so the
        // query falls back to non-seeded execution and the residual filter decides.
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::EdgeIndexScan {
                variable: Arc::from("e"),
                property: Arc::from("flag"),
                value: ScanValue::Literal(Value::Bool(true)),
                cmp: CmpOp::Gt,
                property_projection: None,
            },
            PlanOp::EdgeBindEndpoints {
                edge: Arc::from("e"),
                near: Arc::from("a"),
                far: Arc::from("b"),
                direction: EdgeDirection::PointingRight,
                label: Some(EdgeLabelRef::from("KNOWS")),
                near_property_projection: None,
                far_property_projection: None,
                hop_aux_binding: None,
            },
        ]);
        let anchor = IndexAnchor::from_plans(
            std::slice::from_ref(&plan),
            &BTreeMap::new(),
            &store,
            graph_id,
        )
        .expect("anchor resolution succeeds");
        assert!(anchor.is_none(), "unsupported domain must not seed a shard");
    }
}
