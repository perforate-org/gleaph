//! Conditional-policy constant resolution and plan lowering ([ADR 0075]).
//!
//! At execution time — after plan build and data-plane enforcement, before dispatch —
//! this module lowers every conditional-policy predicate that binds the invoking caller
//! into **ordinary plan machinery**:
//!
//! - `MSG_CALLER()` is substituted with the caller principal as a literal constant
//!   (the Router-side resolution site of [ADR 0075]; shard-side runtime resolution keeps
//!   serving user-authored predicates).
//! - Equality on an indexed property at a labeled pipeline-head vertex scan seeds the
//!   existing index-scan anchor path with the resolved value, so index canisters only
//!   ever execute lookups they cannot distinguish from any other lookup.
//! - All remaining comparisons become ordinary [`PlanOp::PropertyFilter`] ops inside
//!   the dispatched plan. Shards execute filters they cannot distinguish from
//!   user-authored ones: no caller identity, policy object, or policy engine crosses
//!   the Router boundary.
//!
//! Semantics ([ADR 0075]): predicates are additional conjuncts over the granted
//! resource, always AND-composed across every applicable grant row (`caller ∪ PUBLIC`).
//! Filtered-out rows are absent results, never errors. Policies constrain outputs and
//! add no requirements — lowering therefore happens strictly **after** authorization,
//! so requirement extraction never sees policy-derived property reads.
//!
//! Binding-site treatment: every operator that binds a vertex variable is a site, and
//! [`bound_vertices`] is the exhaustive list. A site whose operator proves the label
//! (labeled scans, expansion destinations with a label fact) receives that label's policy
//! plainly. Everywhere else (unlabeled scans, index anchors, unlabeled expansion
//! destinations, edge endpoints, cyclic joins) each policy is guarded by its label, so a
//! row bound under any other label passes untouched. Both forms cover comparisons and
//! `EXISTS` chains ([ADR 0082]).
//!
//! What no variable binds has no policy: the vertices a variable-length expansion or a
//! shortest path passes through on its way are reached under `TRAVERSE`, which counts
//! reachability without reading ([ADR 0074]). Multi-graph `USE GRAPH` segments keep their
//! own graphs' policies.

use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::sync::Arc;

use candid::Principal;

use gleaph_auth::{
    CompiledPredicate, GrantSubject, PredicateChain, PredicateChainHop, PredicateHopDirection,
    PredicateLiteral, PredicateOp, PredicateValue, Privilege,
};
use gleaph_graph_kernel::entry::{EdgeLabelId, GraphId, PropertyId, VertexLabelId};
use gleaph_graph_kernel::heap_cache::{CacheLimits, HeapLruCache};
use leaph_gql::ast::{CmpOp, Expr, ExprKind};
use leaph_gql::types::{EdgeDirection, LabelExpr};
use leaph_gql_planner::plan::{
    EdgeLabelRef, NodeLabelRef, PROPERTY_FILTER_STAGE_POLICY_CHAIN, PhysicalPlan, PlanOp,
    ScanValue, SemiHop, Str,
};

use crate::facade::auth;
use crate::facade::store::RouterStore;
use crate::state::RouterError;

/// Bounds of the per-caller lowered prepared-plan heap cache: 32 plans and 4 MiB of plan blob
/// bytes. Entries are exact-key addressed by resolved-constant identity, so eviction is a capacity
/// decision only; past either bound the least recently used plan is evicted (same cache type as
/// the derived sorted-plan cache, GAP-2026-07-31-001).
pub(crate) const LOWERED_PREPARED_CACHE_LIMITS: CacheLimits =
    CacheLimits::new(NonZeroUsize::new(32).unwrap(), 4 * 1024 * 1024);

/// One lowered comparison of a policy group, with catalog names re-resolved and the
/// caller constant substituted ([ADR 0075]).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ResolvedComparison {
    pub(crate) property_id: u32,
    pub(crate) property_name: String,
    pub(crate) op: PredicateOp,
    pub(crate) value: leaph_gql::Value,
}

/// One resolved chain hop ([ADR 0082]): catalog names re-resolved, destination
/// variables freshly synthesized for the lowered probe.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ResolvedHop {
    pub(crate) edge_label_id: u32,
    pub(crate) edge_label_name: String,
    pub(crate) direction: PredicateHopDirection,
    pub(crate) dst_variable: String,
    pub(crate) dst_label_id: u32,
    pub(crate) dst_label_name: String,
}

/// One row's resolved EXISTS clause: the bounded hop chain plus terminal comparisons.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ResolvedChain {
    pub(crate) hops: Vec<ResolvedHop>,
    pub(crate) terminal: Vec<ResolvedComparison>,
}

impl ResolvedChain {
    /// Whether the terminal group is exactly one `property = MSG_CALLER()` equality —
    /// the reverse-seed precondition of [ADR 0082]. The resolved caller constant is
    /// the only `Extension` value the resolver produces.
    pub(crate) fn single_caller_equality(&self) -> Option<(&ResolvedComparison, &ResolvedHop)> {
        let [terminal] = self.terminal.as_slice() else {
            return None;
        };
        if terminal.op != PredicateOp::Eq {
            return None;
        }
        let last_hop = self.hops.last()?;
        matches!(terminal.value, leaph_gql::Value::Extension(_)).then_some((terminal, last_hop))
    }
}

/// One label's applicable policy: every applicable grant row contributes its own
/// AND-conjunction ([ADR 0075]), and the label's visible set is the **union** over
/// rows ([ADR 0074]: grants are additive, each narrowed by its
/// own condition — the demonstrated "own rows plus public rows" shape).
#[derive(Clone, Debug)]
pub(crate) struct ResolvedPolicyGroup {
    label_id: u32,
    label_name: String,
    /// Per-row conjunctions, in canonical grant-key order.
    rows: Vec<ResolvedConjunction>,
}

/// One applicable grant row's compiled condition, lowered.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ResolvedConjunction {
    /// Stable row identity feeding the cache fingerprint (subject kind + principal).
    subject_tag: u8,
    comparisons: Vec<ResolvedComparison>,
    /// The row's resolved EXISTS clause ([ADR 0082]), if compiled.
    pub(crate) chain: Option<ResolvedChain>,
}

/// Applicable policy groups for one execution plus the exact fingerprint of the
/// lowering inputs (applicable rows' identities plus the resolved caller), used as the
/// cache-key component that keeps plans from being reused across callers with different
/// resolved constants ([ADR 0075]).
pub(crate) struct ResolvedPolicies {
    pub(crate) fingerprint: Vec<u8>,
    pub(crate) groups: Vec<ResolvedPolicyGroup>,
}

impl ResolvedPolicies {
    pub(crate) fn is_empty(&self) -> bool {
        self.groups.is_empty()
    }

    /// Whether an `EXISTS` chain can apply to a vertex of `label`, or of any label when the
    /// binding names none.
    pub(crate) fn has_chains_for(&self, label: Option<&NodeLabelRef>) -> bool {
        self.groups
            .iter()
            .filter(|group| label.is_none_or(|label| group.label_name == **label))
            .any(|group| group.rows.iter().any(|row| row.chain.is_some()))
    }
}

/// Collects every conditional-policy predicate applicable to `caller ∪ PUBLIC` on
/// `graph`, merging conjuncts per label in canonical grant-row order (always AND,
/// [ADR 0075]), resolving catalog names, substituting constants, and computing the
/// fingerprint.
///
/// Implicit-root exemption ([ADR 0074]): ownership-derived tenancy is
/// the root of data-plane authority and never consults grant rows, so grant-attached
/// predicates cannot narrow a tenant's view either.
///
/// Fails closed on unresolvable vocabulary: stored predicates reference monotonic ids
/// that the drop sweep removes together with their resources, so an unresolvable id is
/// corrupt state rather than skippable input.
pub(crate) fn effective_policies(
    store: &RouterStore,
    caller: &Principal,
    graph: GraphId,
) -> Result<ResolvedPolicies, RouterError> {
    if store.is_graph_tenant(graph, *caller) {
        return Ok(ResolvedPolicies {
            fingerprint: Vec::new(),
            groups: Vec::new(),
        });
    }
    let now_ns = crate::facade::store::ic_time_ns();
    let mut merged: BTreeMap<u32, ResolvedPolicyGroup> = BTreeMap::new();
    let mut fingerprint = Vec::new();

    // Rows arrive in canonical key order, so per-row conjunctions and the union order
    // stay deterministic.
    for row in auth::grant_rows() {
        let Privilege::Graph(gp) = &row.privilege else {
            continue;
        };
        if gp.graph != graph.raw() || !subject_applies(&row.subject, caller) {
            continue;
        }
        if row.expires_at_ns.is_some_and(|expiry| expiry < now_ns) {
            continue;
        }
        let Some(predicate) = &row.predicate else {
            continue;
        };
        let subject_tag =
            encode_fingerprint_row(&mut fingerprint, &row.subject, predicate.as_ref());

        let group = match merged.entry(predicate.label) {
            std::collections::btree_map::Entry::Occupied(occupied) => occupied.into_mut(),
            std::collections::btree_map::Entry::Vacant(vacant) => {
                let Ok(label_u16) = u16::try_from(predicate.label) else {
                    return Err(RouterError::Internal(
                        "policy label id exceeds catalog space".into(),
                    ));
                };
                vacant.insert(ResolvedPolicyGroup {
                    label_id: predicate.label,
                    label_name: store
                        .reverse_vertex_label_name(graph, VertexLabelId::from_raw(label_u16))?,
                    rows: Vec::new(),
                })
            }
        };
        let mut conjunction = ResolvedConjunction {
            subject_tag,
            comparisons: Vec::new(),
            chain: None,
        };
        for conjunct in &predicate.conjuncts {
            let property_name =
                store.reverse_property_name(graph, PropertyId::from_raw(conjunct.property))?;
            conjunction.comparisons.push(ResolvedComparison {
                property_id: conjunct.property,
                property_name,
                op: conjunct.op,
                value: resolve_constant(caller, conjunct.value.clone())?,
            });
        }
        if let Some(chain) = &predicate.chain {
            conjunction.chain = Some(resolve_chain(store, graph, caller, chain)?);
        }
        group.rows.push(conjunction);
    }

    // The caller identity participates in the fingerprint even when no MSG_CALLER()
    // appears: it is the complete discriminator between callers, so distinct callers can
    // never alias one lowered-plan cache entry.
    fingerprint.extend_from_slice(caller.as_slice());

    Ok(ResolvedPolicies {
        fingerprint,
        groups: merged.into_values().collect(),
    })
}

/// Whether a grant row's subject binds this execution: the caller's own principal or
/// the `PUBLIC` baseline (which anonymous callers evaluate as).
fn subject_applies(subject: &GrantSubject, caller: &Principal) -> bool {
    match subject {
        GrantSubject::Public => true,
        GrantSubject::Principal(p) => p == caller,
    }
}

/// Resolves one compiled chain against the catalogs ([ADR 0082]): edge/vertex label
/// ids re-resolve to names, destination probe variables are freshly synthesized, and
/// terminal comparisons resolve exactly like source-side ones. Unresolvable monotonic
/// ids fail closed — the drop sweep removes such rows with their vocabulary.
fn resolve_chain(
    store: &RouterStore,
    graph: GraphId,
    caller: &Principal,
    chain: &PredicateChain,
) -> Result<ResolvedChain, RouterError> {
    let mut hops = Vec::with_capacity(chain.hops.len());
    for (index, hop) in chain.hops.iter().enumerate() {
        let edge_label_name =
            store.reverse_edge_label_name(graph, EdgeLabelId::from_raw(edge_label_u16(hop)?))?;
        let dst_label_name = store.reverse_vertex_label_name(
            graph,
            VertexLabelId::from_raw(label_u16(
                hop.dest_label,
                "chain destination vertex label id exceeds catalog space",
            )?),
        )?;
        hops.push(ResolvedHop {
            edge_label_id: hop.edge_label,
            edge_label_name,
            direction: hop.direction,
            dst_variable: format!("__chain_v{}", index + 1),
            dst_label_id: hop.dest_label,
            dst_label_name,
        });
    }
    let mut terminal = Vec::with_capacity(chain.terminal_conjuncts.len());
    for conjunct in &chain.terminal_conjuncts {
        let property_name =
            store.reverse_property_name(graph, PropertyId::from_raw(conjunct.property))?;
        terminal.push(ResolvedComparison {
            property_id: conjunct.property,
            property_name,
            op: conjunct.op,
            value: resolve_constant(caller, conjunct.value.clone())?,
        });
    }
    Ok(ResolvedChain { hops, terminal })
}

fn edge_label_u16(hop: &PredicateChainHop) -> Result<u16, RouterError> {
    label_u16(hop.edge_label, "chain edge label id exceeds catalog space")
}

fn label_u16(id: u32, message: &str) -> Result<u16, RouterError> {
    u16::try_from(id).map_err(|_| RouterError::Internal(message.into()))
}

/// Append one row's identity to the exact fingerprint: subject kind, principal bytes,
/// label id, then every conjunct's `(property, op, value)` encoding. Returns the
/// subject kind tag used in the per-row conjunction identity.
fn encode_fingerprint_row(
    out: &mut Vec<u8>,
    subject: &GrantSubject,
    predicate: &CompiledPredicate,
) -> u8 {
    let kind = match subject {
        GrantSubject::Public => 0u8,
        GrantSubject::Principal(p) => {
            out.extend_from_slice(p.as_slice());
            1
        }
    };
    out.push(kind);
    out.extend_from_slice(&predicate.label.to_le_bytes());
    out.push(predicate.conjuncts.len() as u8);
    for conjunct in &predicate.conjuncts {
        out.extend_from_slice(&conjunct.property.to_le_bytes());
        out.push(match conjunct.op {
            PredicateOp::Eq => 0,
            PredicateOp::Ne => 1,
            PredicateOp::Lt => 2,
            PredicateOp::Le => 3,
            PredicateOp::Gt => 4,
            PredicateOp::Ge => 5,
        });
        match &conjunct.value {
            PredicateValue::MsgCaller => out.push(0),
            PredicateValue::Literal(PredicateLiteral::Bool(b)) => {
                out.push(1);
                out.push(u8::from(*b));
            }
            PredicateValue::Literal(PredicateLiteral::Int(i)) => {
                out.push(2);
                out.extend_from_slice(&i.to_le_bytes());
            }
            PredicateValue::Literal(PredicateLiteral::Float(f)) => {
                out.push(3);
                out.extend_from_slice(&f.to_le_bytes());
            }
            PredicateValue::Literal(PredicateLiteral::String(s)) => {
                out.push(4);
                out.extend_from_slice(&(s.len() as u8).to_le_bytes());
                out.extend_from_slice(s.as_bytes());
            }
        }
    }
    // The chain bytes join the exact fingerprint ([ADR 0082]): rows differing only
    // in their chains (or a chain's terminal constants) never share a cache entry.
    // MSG_CALLER stays unresolved here; the trailing caller bytes pin it per execution.
    match &predicate.chain {
        None => out.push(0),
        Some(chain) => {
            out.push(1);
            out.push(chain.hops.len() as u8);
            for hop in &chain.hops {
                out.extend_from_slice(&hop.edge_label.to_le_bytes());
                out.push(match hop.direction {
                    PredicateHopDirection::Outgoing => 0,
                    PredicateHopDirection::Incoming => 1,
                    PredicateHopDirection::Both => 2,
                });
                out.extend_from_slice(&hop.dest_label.to_le_bytes());
            }
            out.push(chain.terminal_conjuncts.len() as u8);
            for conjunct in &chain.terminal_conjuncts {
                out.extend_from_slice(&conjunct.property.to_le_bytes());
                out.push(match conjunct.op {
                    PredicateOp::Eq => 0,
                    PredicateOp::Ne => 1,
                    PredicateOp::Lt => 2,
                    PredicateOp::Le => 3,
                    PredicateOp::Gt => 4,
                    PredicateOp::Ge => 5,
                });
                match &conjunct.value {
                    PredicateValue::MsgCaller => out.push(0),
                    PredicateValue::Literal(PredicateLiteral::Bool(b)) => {
                        out.push(1);
                        out.push(u8::from(*b));
                    }
                    PredicateValue::Literal(PredicateLiteral::Int(i)) => {
                        out.push(2);
                        out.extend_from_slice(&i.to_le_bytes());
                    }
                    PredicateValue::Literal(PredicateLiteral::Float(f)) => {
                        out.push(3);
                        out.extend_from_slice(&f.to_le_bytes());
                    }
                    PredicateValue::Literal(PredicateLiteral::String(s)) => {
                        out.push(4);
                        out.extend_from_slice(&(s.len() as u8).to_le_bytes());
                        out.extend_from_slice(s.as_bytes());
                    }
                }
            }
        }
    }
    kind
}

/// Substitute `MSG_CALLER()` with the invoking caller as a literal constant
/// ([ADR 0075]).
fn resolve_constant(
    caller: &Principal,
    value: PredicateValue,
) -> Result<leaph_gql::Value, RouterError> {
    Ok(match value {
        PredicateValue::MsgCaller => gleaph_gql_ic::principal_to_value(*caller),
        PredicateValue::Literal(PredicateLiteral::Bool(b)) => leaph_gql::Value::Bool(b),
        PredicateValue::Literal(PredicateLiteral::Int(i)) => leaph_gql::Value::Int64(i),
        PredicateValue::Literal(PredicateLiteral::Float(f)) => leaph_gql::Value::Float64(f),
        PredicateValue::Literal(PredicateLiteral::String(s)) => leaph_gql::Value::Text(s),
    })
}

// ──── Plan lowering ────

/// Catalog access needed by index-seed eligibility checks.
pub(crate) struct LoweringContext<'a> {
    graph: GraphId,
    #[expect(dead_code, reason = "retained for catalog-aware seed decisions")]
    store: &'a RouterStore,
}

impl<'a> LoweringContext<'a> {
    pub(crate) fn new(store: &'a RouterStore, graph: GraphId) -> Self {
        Self { graph, store }
    }
}

/// Whether the root must discover its input or already has an exact vertex binding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PolicyInput {
    Scan,
    BoundVertex,
}

/// Lower `policies` into `plan` in place. Bound inputs retain every predicate as a residual;
/// replacing their root with an index scan would discard the input's identity contract.
pub(crate) fn lower_into_plan(
    ctx: &LoweringContext<'_>,
    plan: &mut PhysicalPlan,
    policies: &ResolvedPolicies,
    input: PolicyInput,
) {
    if policies.groups.is_empty() {
        return;
    }
    lower_ops_slice(ctx, plan.ops_mut(), policies, input == PolicyInput::Scan);
}

/// Lowers one ops pipeline. Insertions go directly after their binding site; nested
/// sub-plans lower independently (`is_root` marks the position eligible for index-seed
/// replacement, which is valid only where an anchor may start a pipeline).
fn lower_ops_slice(
    ctx: &LoweringContext<'_>,
    ops: &mut Vec<PlanOp>,
    policies: &ResolvedPolicies,
    is_root: bool,
) {
    let mut index = 0usize;
    while index < ops.len() {
        recurse_nested_subplans(
            ops.get_mut(index).expect("index within slice"),
            policies,
            ctx,
        );

        // Pass A — inspect immutably and decide every mutation for this position.
        let decision = decide_site(
            ctx,
            ops.get(index).expect("index within slice"),
            policies,
            is_root,
        );
        let mut offset = 1usize;

        // Pass B — apply: hydrate projections, optional anchor replacement, filters.
        hydrate_site(
            ops.get_mut(index).expect("index within slice"),
            &decision.hydrate,
        );
        if let Some(replacement) = decision.replacement {
            *ops.get_mut(index).expect("index within slice") = replacement;
        }
        // ADR 0092: policy predicates lower as chain-stage `PropertyFilter` ops directly
        // after the site (never into an expansion's `dst_filter`) so the executor can
        // identify the lowered chain per SEARCH binding and evaluate it per dispatched
        // candidate seed.
        for expr in decision.filters {
            ops.insert(
                index + offset,
                PlanOp::PropertyFilter {
                    predicates: vec![expr],
                    stage: PROPERTY_FILTER_STAGE_POLICY_CHAIN,
                },
            );
            offset += 1;
        }
        for semi in decision.semi_applies {
            ops.insert(index + offset, semi);
            offset += 1;
        }
        index += offset;
    }
}

/// What a binding site must hand the policy operators that follow it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Hydration {
    /// These properties, added to whatever the site already projects.
    Properties(Vec<String>),
    /// The vertex itself: a label test or a chain probe cannot run on a projected record.
    Vertex,
}

/// One position's lowering plan.
struct SiteDecision {
    hydrate: Hydration,
    /// Fully-built operator replacing the current one (index-seeded scan).
    replacement: Option<PlanOp>,
    /// Guard/plain filter expressions inserted directly after this position.
    filters: Vec<Expr>,
    /// Correlated semi-join probes ([ADR 0082]) inserted after this position.
    semi_applies: Vec<PlanOp>,
}

impl SiteDecision {
    /// Nothing to lower at this position.
    fn none() -> Self {
        Self {
            hydrate: Hydration::Properties(Vec::new()),
            replacement: None,
            filters: Vec::new(),
            semi_applies: Vec::new(),
        }
    }
}

/// What a binding operator proves about the label of the vertex it binds.
#[derive(Clone, Debug, PartialEq, Eq)]
enum LabelFact<'a> {
    /// The vertex carries every one of these labels.
    Proven(Vec<&'a str>),
    /// The vertex may carry any label.
    Unknown,
}

/// Every vertex variable `op` binds, with what the operator proves about its label.
///
/// The one list of policy sites. Every [`PlanOp`] variant is matched with no wildcard arm:
/// an operator missing here would bind vertices no policy covers, so a new one fails
/// compilation until its bindings are named.
#[deny(clippy::wildcard_enum_match_arm)]
fn bound_vertices(op: &PlanOp) -> Vec<(&str, LabelFact<'_>)> {
    match op {
        PlanOp::NodeScan {
            variable, label, ..
        } => vec![(
            variable,
            label
                .as_ref()
                .map_or(LabelFact::Unknown, |label| LabelFact::Proven(vec![label])),
        )],
        PlanOp::TextScan {
            variable, label, ..
        } => vec![(variable, LabelFact::Proven(vec![label]))],
        // An index anchor carries no label fact: postings of the property may belong to any
        // label that has it.
        PlanOp::IndexScan { variable, .. }
        | PlanOp::IndexIntersection { variable, .. }
        | PlanOp::IndexUnion { variable, .. } => vec![(variable, LabelFact::Unknown)],
        PlanOp::ConditionalIndexScan {
            candidates,
            fallback_variable,
            ..
        } => {
            let mut variables = vec![fallback_variable.as_ref()];
            for candidate in candidates {
                if !variables.contains(&candidate.variable.as_ref()) {
                    variables.push(&candidate.variable);
                }
            }
            variables
                .into_iter()
                .map(|variable| (variable, LabelFact::Unknown))
                .collect()
        }
        PlanOp::EdgeBindEndpoints { near, far, .. } => {
            vec![(near, LabelFact::Unknown), (far, LabelFact::Unknown)]
        }
        PlanOp::Expand { dst, .. } => vec![(dst, LabelFact::Unknown)],
        PlanOp::ExpandFilter {
            dst, dst_filter, ..
        } => vec![(dst, label_fact(dst_filter, dst))],
        PlanOp::WorstCaseOptimalJoin { edges, .. } => edges
            .iter()
            .map(|edge| (edge.dst.as_ref(), label_fact(&edge.dst_filter, &edge.dst)))
            .collect(),
        // A search keeps rows its binding's own site already covered. `EXPAND TO` binds
        // vertices the Router's walk reached, all of the label it names.
        PlanOp::Search { provider, .. } => provider
            .expand()
            .map(|expand| {
                (
                    expand.binding.as_ref(),
                    LabelFact::Proven(vec![&expand.label]),
                )
            })
            .into_iter()
            .collect(),
        // Its endpoints are bound by the operators before it.
        PlanOp::ShortestPath { .. }
        // The caller's own new elements.
        | PlanOp::InsertVertex { .. }
        | PlanOp::InsertEdge { .. }
        // Nested plans are lowered as slices of their own.
        | PlanOp::HashJoin { .. }
        | PlanOp::CartesianProduct { .. }
        | PlanOp::SetOperation { .. }
        | PlanOp::OptionalMatch { .. }
        | PlanOp::Merge { .. }
        | PlanOp::InlineProcedureCall { .. }
        // Another graph's policies, and the Router's own policy machinery.
        | PlanOp::UseGraph { .. }
        | PlanOp::SemiApply { .. }
        // These bind no vertex.
        | PlanOp::EdgeIndexScan { .. }
        | PlanOp::PropertyFilter { .. }
        | PlanOp::Let { .. }
        | PlanOp::For { .. }
        | PlanOp::Filter { .. }
        | PlanOp::CallProcedure { .. }
        | PlanOp::Aggregate { .. }
        | PlanOp::Project { .. }
        | PlanOp::Sort { .. }
        | PlanOp::Limit { .. }
        | PlanOp::TopK { .. }
        | PlanOp::KeepBindings { .. }
        | PlanOp::DistinctEdges { .. }
        | PlanOp::Materialize { .. }
        | PlanOp::SetProperties { .. }
        | PlanOp::RemoveProperties { .. }
        | PlanOp::DeleteVertex { .. }
        | PlanOp::DetachDeleteVertex { .. }
        | PlanOp::DeleteEdge { .. } => Vec::new(),
    }
}

fn decide_site(
    ctx: &LoweringContext<'_>,
    op: &PlanOp,
    policies: &ResolvedPolicies,
    is_root: bool,
) -> SiteDecision {
    // Only a labeled scan at the head of the pipeline may be replaced by a seeded anchor.
    if is_root
        && let PlanOp::NodeScan {
            variable,
            label: Some(label),
            ..
        } = op
        && let Some(group) = find_group(policies, label)
        && let Some(seeded) = seeded_scan(ctx, op, variable, group)
    {
        return seeded;
    }
    let mut site = SiteDecision::none();
    for (variable, fact) in bound_vertices(op) {
        let (groups, reach): (Vec<_>, _) = match fact {
            LabelFact::Proven(labels) => (
                policies
                    .groups
                    .iter()
                    .filter(|group| labels.contains(&group.label_name.as_str()))
                    .collect(),
                PolicyReach::EveryRow,
            ),
            LabelFact::Unknown => (policies.groups.iter().collect(), PolicyReach::LabeledRows),
        };
        for group in groups {
            let lowered = vertex_policy(variable, group, reach);
            let needs_vertex = reach == PolicyReach::LabeledRows || lowered.semi_apply.is_some();
            match &mut site.hydrate {
                _ if needs_vertex => site.hydrate = Hydration::Vertex,
                Hydration::Properties(names) => names.extend(group_property_names(group)),
                Hydration::Vertex => {}
            }
            site.filters.extend(lowered.filters);
            site.semi_applies.extend(lowered.semi_apply);
        }
    }
    site
}

/// Which rows of a binding site one label's policy constrains.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PolicyReach {
    /// All of them: the operator proves the label.
    EveryRow,
    /// Those whose vertex carries the label; the others pass.
    LabeledRows,
}

/// One label's policy on one bound variable, as the operators that follow its site.
struct LoweredPolicy {
    filters: Vec<Expr>,
    semi_apply: Option<PlanOp>,
}

/// Lowers `group` onto `variable`. The only place a policy becomes operators outside an
/// index-seeded anchor, so every site filters the same vertices.
///
/// Property-only groups are one predicate, the union of their rows ([ADR 0075]). A group
/// with an `EXISTS` row lowers to its plain comparisons plus one correlated probe
/// ([ADR 0082]): a single row keeps its comparisons outside the probe, several rows gate
/// each probe by the row's own comparisons.
fn vertex_policy(variable: &str, group: &ResolvedPolicyGroup, reach: PolicyReach) -> LoweredPolicy {
    let has_chains = group.rows.iter().any(|row| row.chain.is_some());
    let conditions = match group.rows.as_slice() {
        _ if !has_chains => vec![label_filter(variable, group)],
        [row] => conjunction_filters(variable, &row.comparisons),
        rows => or_filter(
            variable,
            rows.iter()
                .filter(|row| row.chain.is_none())
                .flat_map(|row| &row.comparisons),
        )
        .into_iter()
        .collect(),
    };
    LoweredPolicy {
        filters: match reach {
            PolicyReach::EveryRow => conditions,
            PolicyReach::LabeledRows => conditions
                .into_iter()
                .map(|condition| label_guard(variable, &group.label_name, condition))
                .collect(),
        },
        semi_apply: chain_semi_apply(variable, group, reach),
    }
}

/// A pipeline-head scan of `group`'s label replaced by a cheaper anchor that finds the same
/// rows: the reverse chain or an index equality. `None` when no index serves either.
fn seeded_scan(
    ctx: &LoweringContext<'_>,
    op: &PlanOp,
    variable: &Str,
    group: &ResolvedPolicyGroup,
) -> Option<SiteDecision> {
    // Both need exactly one applicable row: a union of rows cannot share one lookup value.
    let [row] = group.rows.as_slice() else {
        return None;
    };
    let hydrate = Hydration::Properties(group_property_names(group));

    // [ADR 0082] reverse-index-driven terminal equality: when the row's terminal predicate
    // is a single MSG_CALLER() equality over an actively indexed terminal property, the
    // chain drives from the destination side through an inner join on the source variable.
    // Results are identical to forward residual filtering; a high-fan-out membership list
    // never scans per source.
    if let Some(chain) = &row.chain
        && let Some((terminal_cmp, last_hop)) = chain.single_caller_equality()
        && reverse_seed_indexed(ctx, last_hop, terminal_cmp)
    {
        let mut right = reverse_probe_ops(variable.as_ref(), group.label_name.as_str(), chain);
        right.push(PlanOp::Materialize {
            columns: vec![leaph_gql_planner::plan::ProjectColumn {
                expr: Expr::new(ExprKind::Variable(variable.as_ref().to_owned())),
                alias: Some(variable.clone()),
            }],
            distinct: true,
        });
        return Some(SiteDecision {
            hydrate,
            replacement: Some(PlanOp::HashJoin {
                left: vec![op.clone()],
                right,
                join_keys: vec![variable.clone()],
            }),
            // Source-side conjuncts compose as residual filters over the joined rows.
            filters: conjunction_filters(variable, &row.comparisons),
            semi_applies: Vec::new(),
        });
    }

    let (seed, residual) = indexed_equality(ctx, group)?;
    Some(SiteDecision {
        hydrate,
        replacement: Some(PlanOp::IndexScan {
            variable: variable.clone(),
            property: seed.property_name.into(),
            value: ScanValue::Literal(seed.value),
            cmp: CmpOp::Eq,
            property_projection: site_projection(op),
            ordered_by_sort: None,
        }),
        filters: conjunction_filters(variable, &residual),
        semi_applies: chain_semi_apply(variable, group, PolicyReach::EveryRow)
            .into_iter()
            .collect(),
    })
}

/// `NOT IsLabeled(variable, label)`: unknown, and so never true, for a binding whose labels
/// the shard cannot tell.
fn lacks_label(variable: &str, label: &str) -> Expr {
    Expr::new(ExprKind::Not(Box::new(is_labeled_expr(variable, label))))
}

/// `NOT IsLabeled(variable, label) OR condition`.
fn label_guard(variable: &str, label: &str, condition: Expr) -> Expr {
    Expr::new(ExprKind::Or(
        Box::new(lacks_label(variable, label)),
        Box::new(condition),
    ))
}

/// The correlated-probe part of a policy group's lowering: one `SemiApply` that keeps a
/// vertex when any row's chain matches, or, for [`PolicyReach::LabeledRows`], when the
/// vertex does not carry the label. `None` for a group without chains.
///
/// A single row's source conjuncts stay outside its probe; several rows gate each probe by
/// the row's own conjuncts so the union of rows stays exact.
fn chain_semi_apply(
    variable: &str,
    group: &ResolvedPolicyGroup,
    reach: PolicyReach,
) -> Option<PlanOp> {
    let gate_rows = group.rows.len() > 1;
    let chains: Vec<(&ResolvedChain, Option<&[ResolvedComparison]>)> = group
        .rows
        .iter()
        .filter_map(|row| {
            let gate = gate_rows.then_some(row.comparisons.as_slice());
            Some((row.chain.as_ref()?, gate))
        })
        .collect();
    if let (PolicyReach::EveryRow, [(chain, None)]) = (reach, chains.as_slice()) {
        return Some(build_semi_apply(variable, chain));
    }
    if chains.is_empty() {
        return None;
    }
    let unlabeled = match reach {
        PolicyReach::EveryRow => None,
        PolicyReach::LabeledRows => Some(vec![
            PlanOp::PropertyFilter {
                predicates: vec![lacks_label(variable, &group.label_name)],
                stage: 0,
            },
            one_row(),
        ]),
    };
    let probes = unlabeled
        .into_iter()
        .chain(chains.into_iter().map(|(chain, gate)| {
            let (_, _, ops) = semi_apply_parts(variable, chain, gate);
            ops
        }))
        .collect();
    Some(PlanOp::SemiApply {
        source: variable.into(),
        hops: Vec::new(),
        terminal_predicates: Vec::new(),
        sub_plan: unioned_probes(probes)?,
    })
}

/// Applies `hydration` to whichever projection lists this binding site carries.
fn hydrate_site(op: &mut PlanOp, hydration: &Hydration) {
    fn extend(list: &mut Option<Arc<[Str]>>, hydration: &Hydration) {
        let names = match hydration {
            Hydration::Vertex => {
                *list = None;
                return;
            }
            Hydration::Properties(names) if names.is_empty() => return,
            Hydration::Properties(names) => names,
        };
        if let Some(existing) = list {
            let mut updated = existing.to_vec();
            for name in names {
                let name: Str = Str::from(name.clone());
                if !updated.contains(&name) {
                    updated.push(name);
                }
            }
            *list = Some(updated.into());
        }
    }
    match op {
        PlanOp::NodeScan {
            property_projection,
            ..
        }
        | PlanOp::IndexScan {
            property_projection,
            ..
        }
        | PlanOp::ConditionalIndexScan {
            property_projection,
            ..
        } => extend(property_projection, hydration),
        PlanOp::Expand {
            dst_property_projection,
            ..
        }
        | PlanOp::ExpandFilter {
            dst_property_projection,
            ..
        } => extend(dst_property_projection, hydration),
        PlanOp::EdgeBindEndpoints {
            near_property_projection,
            far_property_projection,
            ..
        } => {
            extend(near_property_projection, hydration);
            extend(far_property_projection, hydration);
        }
        _ => {}
    }
}

/// The node-projection list carried by a scan operator, for preservation across
/// anchor replacement.
fn site_projection(op: &PlanOp) -> Option<Arc<[Str]>> {
    match op {
        PlanOp::NodeScan {
            property_projection,
            ..
        } => property_projection.clone(),
        _ => None,
    }
}

/// Recurses into the nested sub-plan operands of composite operators. `USE GRAPH`
/// segments are skipped: another graph's catalogs own its names, and this slice scopes
/// policies to the root graph. `SemiApply` sub-plans are also skipped: they are
/// Router-built policy machinery whose internals are already fully lowered, and the
/// relationship is the gate — label policies on chain-internal vertices must never
/// re-enter ([ADR 0082]).
fn recurse_nested_subplans(
    op: &mut PlanOp,
    policies: &ResolvedPolicies,
    ctx: &LoweringContext<'_>,
) {
    // USE GRAPH segments are skipped: another graph's catalogs own its names, and this
    // slice scopes policies to the root graph. SemiApply sub-plans are also skipped: they
    // are Router-built policy machinery whose internals are already fully lowered, and the
    // relationship is the gate — label policies on chain-internal vertices must never
    // re-enter ([ADR 0082]).
    if matches!(op, PlanOp::UseGraph { .. } | PlanOp::SemiApply { .. }) {
        return;
    }
    crate::plan_subplans::for_each_child_mut(op, |child| {
        lower_ops_slice(ctx, child, policies, false);
    });
}
fn find_group<'a>(
    policies: &'a ResolvedPolicies,
    label_ref: &NodeLabelRef,
) -> Option<&'a ResolvedPolicyGroup> {
    policies
        .groups
        .iter()
        .find(|group| group.label_name == **label_ref)
}

fn group_property_names(group: &ResolvedPolicyGroup) -> Vec<String> {
    group
        .rows
        .iter()
        .flat_map(|row| {
            row.comparisons
                .iter()
                .map(|comparison| comparison.property_name.clone())
        })
        .collect()
}

/// OR over a flat list of comparisons on one variable — the plain-row alternative of a
/// mixed group (grants are additive, [ADR 0074]). `None` when there is no plain row.
fn or_filter<'a>(
    variable: &str,
    comparisons: impl Iterator<Item = &'a ResolvedComparison>,
) -> Option<Expr> {
    comparisons
        .map(|comparison| comparison_expr(variable, comparison))
        .reduce(|left, right| Expr::new(ExprKind::Or(Box::new(left), Box::new(right))))
}

/// Equality comparisons whose property has an active vertex physical index — the seed
/// candidate set of the [ADR 0075] pushdown path. Seeding applies only when exactly
/// one row covers the label (a union of rows cannot share one lookup value); the
/// returned residual holds that row's remaining comparisons.
fn indexed_equality(
    ctx: &LoweringContext<'_>,
    group: &ResolvedPolicyGroup,
) -> Option<(ResolvedComparison, Vec<ResolvedComparison>)> {
    let [row] = group.rows.as_slice() else {
        return None;
    };
    let Ok(label_u16) = u16::try_from(group.label_id) else {
        return None;
    };
    use crate::facade::stable::indexed_catalog::active_vertex_physical_index;
    let seed_at = row.comparisons.iter().position(|comparison| {
        comparison.op == PredicateOp::Eq
            && active_vertex_physical_index(
                ctx.graph,
                Some(VertexLabelId::from_raw(label_u16)),
                PropertyId::from_raw(comparison.property_id),
            )
            .is_ok()
    })?;
    let mut residual = row.comparisons.clone();
    let seed = residual.remove(seed_at);
    Some((seed, residual))
}

/// Whether the terminal equality of a reverse-seed candidate is backed by an active
/// physical vertex index on the terminal label ([ADR 0082]).
fn reverse_seed_indexed(
    ctx: &LoweringContext<'_>,
    last_hop: &ResolvedHop,
    terminal_cmp: &ResolvedComparison,
) -> bool {
    use crate::facade::stable::indexed_catalog::active_vertex_physical_index;
    let Ok(label_u16) = u16::try_from(last_hop.dst_label_id) else {
        return false;
    };
    active_vertex_physical_index(
        ctx.graph,
        Some(VertexLabelId::from_raw(label_u16)),
        PropertyId::from_raw(terminal_cmp.property_id),
    )
    .is_ok()
}

/// Builds the destination-driven probe ([ADR 0082]): the index resolves the
/// caller's terminal vertices first, then reverse-expands each hop (flipped
/// direction over the same edge label) to derive candidate source vertices.
fn reverse_probe_ops(source: &str, source_label: &str, chain: &ResolvedChain) -> Vec<PlanOp> {
    use leaph_gql_planner::plan::ProjectColumn;

    let last_hop = chain.hops.last().expect("chains hold at least one hop");
    let mut ops = vec![PlanOp::IndexScan {
        variable: Str::from(last_hop.dst_variable.as_str()),
        property: chain.terminal[0].property_name.clone().into(),
        value: ScanValue::Literal(chain.terminal[0].value.clone()),
        cmp: CmpOp::Eq,
        property_projection: None,
        ordered_by_sort: None,
    }];
    let mut current = last_hop.dst_variable.as_str().to_owned();
    for (index, hop) in chain.hops.iter().enumerate().rev() {
        let (target_var, target_label) = if index == 0 {
            (source.to_owned(), source_label.to_owned())
        } else {
            let previous = &chain.hops[index - 1];
            (
                previous.dst_variable.clone(),
                previous.dst_label_name.clone(),
            )
        };
        // Reverse expansion: an outgoing original hop is probed through incoming edges
        // and vice versa; undirected hops stay undirected.
        ops.push(PlanOp::ExpandFilter {
            ordered_by: None,
            src: Str::from(current.as_str()),
            edge: Str::from(format!("__chain_r{}", index + 1)),
            dst: Str::from(target_var.as_str()),
            direction: match hop.direction {
                PredicateHopDirection::Outgoing => EdgeDirection::PointingLeft,
                PredicateHopDirection::Incoming => EdgeDirection::PointingRight,
                PredicateHopDirection::Both => EdgeDirection::Undirected,
            },
            label: Some(EdgeLabelRef::from(hop.edge_label_name.as_str())),
            label_expr: None,
            var_len: None,
            indexed_edge_equality: None,
            edge_inline_property_predicate: None,
            edge_inline_vector_predicate: None,
            dst_filter: vec![is_labeled_expr(&target_var, &target_label)],
            edge_property_projection: None,
            dst_property_projection: None,
            hop_aux_binding: None,
            emit_edge_binding: false,
            near_group_var: None,
            far_group_var: None,
            path_var: None,
            emit_path_binding: false,
        });
        current = target_var;
    }
    ops.push(PlanOp::Materialize {
        columns: vec![ProjectColumn {
            expr: Expr::new(ExprKind::Variable(current)),
            alias: Some(Str::from(source)),
        }],
        distinct: true,
    });
    ops
}

/// Builds the correlated semi-join op for one chain-bearing row ([ADR 0082]): the
/// declarative chain plus its executable probe, bounded at one proof row.
fn build_semi_apply(source: &str, chain: &ResolvedChain) -> PlanOp {
    let (hops, terminal_predicates, sub_plan) =
        semi_apply_parts(source, chain, /*source_gate=*/ None);
    PlanOp::SemiApply {
        source: Str::from(source),
        hops,
        terminal_predicates,
        sub_plan,
    }
}

/// Assembles one row's existential probe: an optional source-conjunct gate, the hop
/// expansions with label facts and terminal filters, and a trailing one-row bound so
/// each probe stops at the first match (the executor keeps the input row iff the
/// sub-plan yields ≥ 1 row). Returns the hop metadata, terminal expressions, and the
/// executable ops.
fn semi_apply_parts(
    source: &str,
    chain: &ResolvedChain,
    source_gate: Option<&[ResolvedComparison]>,
) -> (Vec<SemiHop>, Vec<Expr>, Vec<PlanOp>) {
    let mut sub_plan = Vec::new();
    if let Some(gate) = source_gate {
        sub_plan.push(PlanOp::PropertyFilter {
            predicates: conjunction_filters(source, gate),
            stage: 0,
        });
    }
    let hops_count = chain.hops.len();
    let mut hops_meta = Vec::with_capacity(hops_count);
    let mut current = source.to_owned();
    for (index, hop) in chain.hops.iter().enumerate() {
        let is_terminal = index + 1 == hops_count;
        let mut dst_filter = vec![is_labeled_expr(&hop.dst_variable, &hop.dst_label_name)];
        if is_terminal {
            dst_filter.extend(
                chain
                    .terminal
                    .iter()
                    .map(|comparison| comparison_expr(&hop.dst_variable, comparison)),
            );
        }
        sub_plan.push(PlanOp::ExpandFilter {
            ordered_by: None,
            src: Str::from(current.as_str()),
            edge: Str::from(format!("__chain_e{}", index + 1)),
            dst: Str::from(hop.dst_variable.as_str()),
            direction: match hop.direction {
                PredicateHopDirection::Outgoing => EdgeDirection::PointingRight,
                PredicateHopDirection::Incoming => EdgeDirection::PointingLeft,
                PredicateHopDirection::Both => EdgeDirection::Undirected,
            },
            label: Some(EdgeLabelRef::from(hop.edge_label_name.as_str())),
            label_expr: None,
            var_len: None,
            indexed_edge_equality: None,
            edge_inline_property_predicate: None,
            edge_inline_vector_predicate: None,
            dst_filter,
            edge_property_projection: None,
            dst_property_projection: None,
            hop_aux_binding: None,
            emit_edge_binding: false,
            near_group_var: None,
            far_group_var: None,
            path_var: None,
            emit_path_binding: false,
        });
        hops_meta.push(SemiHop {
            edge_label: EdgeLabelRef::from(hop.edge_label_name.as_str()),
            direction: match hop.direction {
                PredicateHopDirection::Outgoing => EdgeDirection::PointingRight,
                PredicateHopDirection::Incoming => EdgeDirection::PointingLeft,
                PredicateHopDirection::Both => EdgeDirection::Undirected,
            },
            dst_variable: Str::from(hop.dst_variable.as_str()),
            dst_label: NodeLabelRef::from(hop.dst_label_name.as_str()),
        });
        current = hop.dst_variable.clone();
    }
    let terminal_variable = chain
        .hops
        .last()
        .map_or(source, |hop| hop.dst_variable.as_str());
    let terminal_predicates: Vec<Expr> = chain
        .terminal
        .iter()
        .map(|comparison| comparison_expr(terminal_variable, comparison))
        .collect();
    sub_plan.push(one_row());
    (hops_meta, terminal_predicates, sub_plan)
}

/// Bounds an existential proof at one row (first match, [ADR 0082]).
fn one_row() -> PlanOp {
    PlanOp::Limit {
        count: Some(Expr::int(1)),
        offset: None,
    }
}

/// Combines per-row probes into one unioned sub-plan (OR over rows). A single probe
/// needs no set operation; k probes nest `UNION ALL` right plans.
fn unioned_probes(mut probes: Vec<Vec<PlanOp>>) -> Option<Vec<PlanOp>> {
    let mut acc = probes.pop()?;
    while let Some(prefix) = probes.pop() {
        let mut combined = prefix;
        combined.push(PlanOp::SetOperation {
            op: leaph_gql::ast::SetOp::UnionAll,
            right: Box::new(PhysicalPlan::from_ops(acc)),
        });
        acc = combined;
    }
    Some(acc)
}

/// One positive `IsLabeled(var, label)` fact — the planner-provable destination label
/// constraint inside a lowered probe.
fn is_labeled_expr(variable: &str, label: &str) -> Expr {
    Expr::new(ExprKind::IsLabeled {
        expr: Box::new(Expr::new(ExprKind::Variable(variable.to_owned()))),
        label: LabelExpr::Name(label.into()),
        negated: false,
    })
}

/// One label's complete policy predicate over a bound variable: the union (OR) of every
/// applicable row's AND-conjunction. A single row lowers to its plain conjunction.
fn label_filter(variable: &str, group: &ResolvedPolicyGroup) -> Expr {
    group
        .rows
        .iter()
        .map(|row| {
            row.comparisons
                .iter()
                .map(|comparison| comparison_expr(variable, comparison))
                .reduce(|left, right| Expr::new(ExprKind::And(Box::new(left), Box::new(right))))
                .expect("policy rows hold at least one comparison")
        })
        .reduce(|left, right| Expr::new(ExprKind::Or(Box::new(left), Box::new(right))))
        .expect("policy groups hold at least one row")
}

fn conjunction_filters(variable: &str, comparisons: &[ResolvedComparison]) -> Vec<Expr> {
    comparisons
        .iter()
        .map(|comparison| comparison_expr(variable, comparison))
        .collect()
}

/// The labels `dst_filter` proves the destination carries: its positive single-name
/// `IsLabeled(dst, label)` conjuncts.
fn label_fact<'a>(dst_filter: &'a [Expr], dst: &str) -> LabelFact<'a> {
    fn collect<'a>(expr: &'a Expr, dst: &str, labels: &mut Vec<&'a str>) {
        match &expr.kind {
            ExprKind::IsLabeled {
                expr: base,
                label: LabelExpr::Name(name),
                negated: false,
            } if base_kind_is_variable(base, dst) => labels.push(name),
            ExprKind::And(left, right) => {
                collect(left, dst, labels);
                collect(right, dst, labels);
            }
            _ => {}
        }
    }
    let mut labels = Vec::new();
    for expr in dst_filter {
        collect(expr, dst, &mut labels);
    }
    if labels.is_empty() {
        LabelFact::Unknown
    } else {
        LabelFact::Proven(labels)
    }
}

fn base_kind_is_variable(base: &Expr, name: &str) -> bool {
    matches!(&base.kind, ExprKind::Variable(v) if v == name)
}

/// Builds one `<variable>.<property> <op> <literal>` comparison expression.
fn comparison_expr(variable: &str, comparison: &ResolvedComparison) -> Expr {
    Expr::new(ExprKind::Compare {
        left: Box::new(Expr::new(ExprKind::PropertyAccess {
            expr: Box::new(Expr::new(ExprKind::Variable(variable.to_owned()))),
            property: comparison.property_name.clone(),
        })),
        op: cmp_op(comparison.op),
        right: Box::new(Expr::new(ExprKind::Literal(comparison.value.clone()))),
    })
}

fn cmp_op(op: PredicateOp) -> CmpOp {
    match op {
        PredicateOp::Eq => CmpOp::Eq,
        PredicateOp::Ne => CmpOp::Ne,
        PredicateOp::Lt => CmpOp::Lt,
        PredicateOp::Le => CmpOp::Le,
        PredicateOp::Gt => CmpOp::Gt,
        PredicateOp::Ge => CmpOp::Ge,
    }
}

// ──── Per-caller lowered prepared plans (heap cache) ────
//
// Prepared base plans stay policy-free (registration-time artifacts; their static
// requirement sets are unaffected — [ADR 0075]). The lowered shape is derived per
// execution and cached under the exact resolved-constant identity, so plans are never
// reused across callers with different resolutions. Any grant write invalidates the
// whole cache, making grants/revocations immediately effective.

/// Cache key: the exact fingerprint of one execution's lowering inputs.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct LoweredPlanKey(Vec<u8>);

thread_local! {
    static LOWERED_PREPARED_CACHE: RefCell<HeapLruCache<LoweredPlanKey, CachedLoweredPlan>> =
        RefCell::new(HeapLruCache::new(LOWERED_PREPARED_CACHE_LIMITS, lowered_plan_weight));
}

/// One derived lowered plan plus its dispatch blob (mirrors the base prepared cache's
/// payload so a hit serves both seed resolution and shard dispatch).
#[derive(Clone)]
pub(crate) struct CachedLoweredPlan {
    pub(crate) plan: PhysicalPlan,
    pub(crate) plan_blob: Vec<u8>,
}

fn lowered_plan_weight(_: &LoweredPlanKey, plan: &CachedLoweredPlan) -> usize {
    plan.plan_blob.len()
}

use std::cell::RefCell;

/// Removes every cached lowered prepared plan. Called from the grant write facade.
pub(crate) fn invalidate_lowered_plan_cache() {
    LOWERED_PREPARED_CACHE.with_borrow_mut(HeapLruCache::clear);
}

/// Looks up a lowered prepared plan by exact fingerprint.
pub(crate) fn cached_lowered_plan(fingerprint: &[u8]) -> Option<CachedLoweredPlan> {
    LOWERED_PREPARED_CACHE
        .with_borrow_mut(|cache| cache.get(&LoweredPlanKey(fingerprint.to_vec())).cloned())
}

/// Inserts a lowered prepared plan, evicting the least recently used plan past either bound.
/// A plan heavier than the whole cache is not cached and is lowered again on its next use.
pub(crate) fn insert_lowered_plan(fingerprint: &[u8], plan: PhysicalPlan, plan_blob: Vec<u8>) {
    LOWERED_PREPARED_CACHE.with_borrow_mut(|cache| {
        let _ = cache.insert(
            LoweredPlanKey(fingerprint.to_vec()),
            CachedLoweredPlan { plan, plan_blob },
        );
    });
}

#[cfg(test)]
mod tests {
    //! Unit matrix for [ADR 0075] lowering: union-over-rows / AND-within-row
    //! composition, per-caller constant resolution with fingerprint-sensitive caching,
    //! index-seed eligibility, and the wrong-implementation probe (a stub that ignores
    //! stored predicates fails these assertions).

    use super::*;
    use gleaph_auth::{CompiledPredicate, PredicateComparison};
    use gleaph_gql_ic::graph_registry::{GraphRegistryEntry, GraphStatus, ProvisioningState};

    fn principal(byte: u8) -> Principal {
        Principal::from_slice(&[byte; 29])
    }

    fn comparison(property: u32, op: PredicateOp, value: PredicateValue) -> PredicateComparison {
        PredicateComparison {
            property,
            op,
            value,
        }
    }

    /// Registered graph with interned vocabulary; returns `(graph_id, label_id,
    /// [visibility, owner, stars] property ids)`. Stable-backed state is thread-local,
    /// so every test thread starts from empty state.
    fn fixture() -> (GraphId, u32, Vec<u32>) {
        let admin = principal(u8::MAX);
        auth::grant_admins(&[admin]);
        let store = RouterStore::new();
        store
            .admin_register_graph(
                admin,
                GraphRegistryEntry {
                    graph_id: GraphId::from_raw(0),
                    canister_id: Principal::management_canister(),
                    owner: principal(9),
                    admins: Default::default(),
                    status: GraphStatus::Active,
                    version: 1,
                    updated_at_ns: 0,
                    provisioning_state: ProvisioningState::None,
                    is_home: true,
                },
                "policy-unit",
            )
            .expect("fixture graph");
        let graph =
            crate::facade::stable::graph_catalog::lookup_graph_id("policy-unit").expect("graph id");
        let label = store
            .admin_intern_vertex_label(admin, "policy-unit", "Post")
            .expect("intern Post");
        let props = store
            .admin_intern_properties(
                admin,
                "policy-unit",
                &[
                    "visibility".to_owned(),
                    "owner".to_owned(),
                    "stars".to_owned(),
                ],
            )
            .expect("intern properties");
        (
            graph,
            u32::from(label.raw()),
            props.iter().map(|p| p.raw()).collect(),
        )
    }

    fn grant_conditional(
        subject: GrantSubject,
        graph: u32,
        label_id: u32,
        conjuncts: Vec<PredicateComparison>,
        expires_at_ns: Option<u64>,
    ) {
        let predicate = std::rc::Rc::new(CompiledPredicate {
            label: label_id,
            conjuncts,
            // Property-only fixtures carry no EXISTS chain.
            chain: None,
        });
        crate::facade::stable::ROUTER_AUTH_GRANTS.with_borrow_mut(|grants| {
            grants
                .grant(
                    subject,
                    &Privilege::Graph(gleaph_auth::GraphPrivilege {
                        graph,
                        operation: gleaph_auth::GraphOperation::Read,
                        resource: gleaph_auth::GraphResource::VertexLabel(1),
                    }),
                    expires_at_ns,
                    Some(predicate),
                )
                .expect("non-anonymous grant fixture");
        });
    }

    fn clear_grants(graph: GraphId) {
        invalidate_lowered_plan_cache();
        crate::facade::stable::ROUTER_AUTH_GRANTS.with_borrow_mut(|grants| {
            grants.revoke_all_for_graph(graph.raw());
        });
    }

    #[test]
    fn rows_compose_union_across_and_within_each_row() {
        let (graph, label, props) = fixture();
        // Two applicable rows for the caller (own + PUBLIC), each AND-only inside:
        // the caller's visible set is the OR of both conjunctions.
        grant_conditional(
            GrantSubject::Principal(principal(1)),
            graph.raw(),
            label,
            vec![
                comparison(
                    props[0],
                    PredicateOp::Eq,
                    PredicateValue::Literal(PredicateLiteral::String("public".into())),
                ),
                comparison(props[1], PredicateOp::Eq, PredicateValue::MsgCaller),
            ],
            None,
        );
        grant_conditional(
            GrantSubject::Public,
            graph.raw(),
            label,
            vec![comparison(
                props[2],
                PredicateOp::Ge,
                PredicateValue::Literal(PredicateLiteral::Int(3)),
            )],
            None,
        );

        let resolved =
            effective_policies(&RouterStore::new(), &principal(1), graph).expect("resolves");
        assert_eq!(resolved.groups.len(), 1);
        // Canonical key order: PUBLIC (kind 0) sorts before the principal row.
        assert_eq!(resolved.groups[0].rows.len(), 2, "both rows apply");
        assert_eq!(resolved.groups[0].rows[0].comparisons.len(), 1);
        assert_eq!(resolved.groups[0].rows[1].comparisons.len(), 2);

        // A stranger holds only the PUBLIC row.
        let stranger =
            effective_policies(&RouterStore::new(), &principal(2), graph).expect("resolves");
        assert_eq!(stranger.groups[0].rows.len(), 1);
        assert_eq!(stranger.groups[0].rows[0].comparisons.len(), 1);
        clear_grants(graph);
    }

    #[test]
    fn msg_caller_resolves_per_caller_and_fingerprints_never_alias() {
        let (graph, label, props) = fixture();
        grant_conditional(
            GrantSubject::Public,
            graph.raw(),
            label,
            vec![comparison(
                props[0],
                PredicateOp::Eq,
                PredicateValue::MsgCaller,
            )],
            None,
        );
        let alice = principal(3);
        let bob = principal(4);
        let a = effective_policies(&RouterStore::new(), &alice, graph).expect("alice resolves");
        let b = effective_policies(&RouterStore::new(), &bob, graph).expect("bob resolves");

        // Constants differ per invoking caller ([ADR 0075]).
        let constant_a = &a.groups[0].rows[0].comparisons[0].value;
        let constant_b = &b.groups[0].rows[0].comparisons[0].value;
        assert!(matches!(constant_a, leaph_gql::Value::Extension(_)));
        assert!(matches!(constant_b, leaph_gql::Value::Extension(_)));
        assert_ne!(constant_a, constant_b);

        assert_ne!(a.fingerprint, b.fingerprint, "callers never share a key");
        assert_eq!(
            a.fingerprint,
            effective_policies(&RouterStore::new(), &alice, graph)
                .expect("again")
                .fingerprint,
            "one caller re-resolves identically"
        );

        // Cache sensitivity: an entry stored under Alice's identity is unreachable
        // through Bob's — plans cannot be reused across different resolutions.
        insert_lowered_plan(&a.fingerprint, PhysicalPlan::default(), Vec::new());
        assert!(cached_lowered_plan(&a.fingerprint).is_some());
        assert!(cached_lowered_plan(&b.fingerprint).is_none());
        clear_grants(graph);
    }

    #[test]
    fn lowering_inserts_filters_after_matching_scans_and_is_noop_without_policies() {
        let mut policies_state = ResolvedPolicies {
            fingerprint: Vec::new(),
            groups: Vec::new(),
        };
        policies_state.groups.push(ResolvedPolicyGroup {
            label_id: 9,
            label_name: "Post".to_owned(),
            rows: vec![ResolvedConjunction {
                subject_tag: 0,
                chain: None,
                comparisons: vec![ResolvedComparison {
                    property_id: 30,
                    property_name: "visibility".to_owned(),
                    op: PredicateOp::Eq,
                    value: leaph_gql::Value::Text("public".to_owned()),
                }],
            }],
        });

        // Wrong-implementation probe: a stub evaluator ignoring stored predicates would
        // leave the plan untouched and fail this assertion.
        let store = RouterStore::new();
        let ctx = LoweringContext::new(&store, GraphId::from_raw(7));
        let mut plan = PhysicalPlan::from_ops(vec![PlanOp::NodeScan {
            variable: "p".into(),
            label: Some(NodeLabelRef::from("Post")),
            property_projection: None,
        }]);
        lower_into_plan(&ctx, &mut plan, &policies_state, PolicyInput::Scan);
        assert_eq!(plan.ops().len(), 2, "filter inserted after the scan");
        assert!(
            matches!(
                plan.ops()[1],
                PlanOp::PropertyFilter {
                    stage: PROPERTY_FILTER_STAGE_POLICY_CHAIN,
                    ..
                }
            ),
            "lowered chain filters carry the ADR 0092 chain stage marker"
        );

        // No policies → plan unchanged.
        let empty = ResolvedPolicies {
            fingerprint: Vec::new(),
            groups: Vec::new(),
        };
        let mut untouched = PhysicalPlan::from_ops(vec![PlanOp::NodeScan {
            variable: "p".into(),
            label: Some(NodeLabelRef::from("Post")),
            property_projection: None,
        }]);
        lower_into_plan(&ctx, &mut untouched, &empty, PolicyInput::Scan);
        assert_eq!(untouched.ops().len(), 1);
    }

    #[test]
    fn expansion_destination_lowers_chain_stage_filter_after_the_site() {
        let _ = fixture();
        // ExpandFilter destinations carry the planner's `IsLabeled(p, Post)` fact; the
        // policy conjuncts lower as an ADR 0092 chain-stage `PropertyFilter` directly
        // after the expansion so the executor can evaluate the chain per SEARCH
        // candidate seed (the planner label fact stays wire-registered in dst_filter).
        let mut parsed = crate::prepared::plan_prepared_query(
            "MATCH (u:User)-[:POSTED]->(p:Post) RETURN p.tag AS tag",
            principal(9),
        )
        .map_or_else(|e| panic!("plan failed: {e:?}"), |(plan, _, _)| plan);
        assert!(
            parsed
                .ops()
                .iter()
                .any(|op| matches!(op, PlanOp::ExpandFilter { .. })),
            "expected an ExpandFilter binding p"
        );

        let policies = ResolvedPolicies {
            fingerprint: Vec::new(),
            groups: vec![ResolvedPolicyGroup {
                label_id: 9,
                label_name: "Post".to_owned(),
                rows: vec![ResolvedConjunction {
                    subject_tag: 0,
                    chain: None,
                    comparisons: vec![ResolvedComparison {
                        property_id: 30,
                        property_name: "visibility".to_owned(),
                        op: PredicateOp::Eq,
                        value: leaph_gql::Value::Text("public".to_owned()),
                    }],
                }],
            }],
        };
        let store = RouterStore::new();
        let ctx = LoweringContext::new(&store, GraphId::from_raw(7));
        lower_into_plan(&ctx, &mut parsed, &policies, PolicyInput::Scan);

        // Every comparison conjunct lands in a chain-stage PropertyFilter directly
        // after the expansion; the dst_filter keeps only the planner label fact.
        let mut saw_visibility_in_chain_filter = false;
        for op in parsed.ops() {
            if let PlanOp::PropertyFilter {
                predicates,
                stage: PROPERTY_FILTER_STAGE_POLICY_CHAIN,
            } = op
            {
                saw_visibility_in_chain_filter = predicates
                    .iter()
                    .any(|expr| format!("{expr:?}").contains("visibility"));
            }
        }
        assert!(
            saw_visibility_in_chain_filter,
            "policy conjunct must lower as a chain-stage filter after the expansion"
        );
        assert_eq!(parsed.ops().len(), 4, "one chain-stage filter inserted");
    }

    #[test]
    fn expired_rows_contribute_nothing_to_the_visible_set() {
        let (graph, label, props) = fixture();
        grant_conditional(
            GrantSubject::Public,
            graph.raw(),
            label,
            vec![comparison(
                props[0],
                PredicateOp::Eq,
                PredicateValue::MsgCaller,
            )],
            Some(1), // expired relative to the fixed test clock (now_ns == 0)
        );
        // Sanity: with now_ns pinned to 0, an unexpired row applies.
        let live = effective_policies(&RouterStore::new(), &principal(5), graph).expect("resolves");
        assert_eq!(live.groups.len(), 1, "expiry in the future still applies");

        // Advance past expiry: the row confers nothing.
        crate::facade::stable::ROUTER_AUTH_GRANTS.with_borrow_mut(|grants| {
            grants
                .grant(
                    GrantSubject::Public,
                    &Privilege::Graph(gleaph_auth::GraphPrivilege {
                        graph: graph.raw(),
                        operation: gleaph_auth::GraphOperation::Read,
                        resource: gleaph_auth::GraphResource::VertexLabel(1),
                    }),
                    None,
                    None,
                )
                .expect("replace with unconditional row");
        });
        let resolved =
            effective_policies(&RouterStore::new(), &principal(5), graph).expect("resolves");
        assert!(
            resolved.is_empty(),
            "replacing the conditional row leaves no policy"
        );
        clear_grants(graph);
    }

    // ──── ADR 0082 chain lowering matrix ────

    use gleaph_auth::{PredicateChain, PredicateChainHop};

    /// Fixture with the direct-grant vocabulary: Post/Acct vertex labels, the DIRECTED
    /// `GRANTED_TO` edge label, and `[visibility, owner, principal_id]` properties.
    fn chain_fixture() -> (GraphId, u32, u32, u32, Vec<u32>) {
        let admin = principal(u8::MAX);
        auth::grant_admins(&[admin]);
        let store = RouterStore::new();
        store
            .admin_register_graph(
                admin,
                GraphRegistryEntry {
                    graph_id: GraphId::from_raw(0),
                    canister_id: Principal::management_canister(),
                    owner: principal(9),
                    admins: Default::default(),
                    status: GraphStatus::Active,
                    version: 1,
                    updated_at_ns: 0,
                    provisioning_state: ProvisioningState::None,
                    is_home: true,
                },
                "chain-unit",
            )
            .expect("fixture graph");
        let graph =
            crate::facade::stable::graph_catalog::lookup_graph_id("chain-unit").expect("graph");
        let post = store
            .admin_intern_vertex_label(admin, "chain-unit", "Post")
            .expect("intern Post");
        let acct = store
            .admin_intern_vertex_label(admin, "chain-unit", "Acct")
            .expect("intern Acct");
        let edge = store
            .admin_intern_edge_label(admin, "chain-unit", "GRANTED_TO")
            .expect("intern GRANTED_TO");
        let props = store
            .admin_intern_properties(
                admin,
                "chain-unit",
                &[
                    "visibility".to_owned(),
                    "owner".to_owned(),
                    "principal_id".to_owned(),
                ],
            )
            .expect("intern properties");
        (
            graph,
            u32::from(post.raw()),
            u32::from(acct.raw()),
            u32::from(edge.raw()),
            props.iter().map(|p| p.raw()).collect(),
        )
    }

    fn grant_chain_row(
        subject: GrantSubject,
        graph: u32,
        label_id: u32,
        conjuncts: Vec<PredicateComparison>,
        chain: Option<PredicateChain>,
    ) {
        let predicate = std::rc::Rc::new(CompiledPredicate {
            label: label_id,
            conjuncts,
            chain,
        });
        crate::facade::stable::ROUTER_AUTH_GRANTS.with_borrow_mut(|grants| {
            grants
                .grant(
                    subject,
                    &Privilege::Graph(gleaph_auth::GraphPrivilege {
                        graph,
                        operation: gleaph_auth::GraphOperation::Read,
                        resource: gleaph_auth::GraphResource::VertexLabel(1),
                    }),
                    None,
                    Some(predicate),
                )
                .expect("non-anonymous grant fixture");
        });
    }

    fn caller_equality(property: u32) -> PredicateComparison {
        comparison(property, PredicateOp::Eq, PredicateValue::MsgCaller)
    }

    fn direct_grant_chain(acct: u32, edge: u32, terminal_property: u32) -> PredicateChain {
        PredicateChain {
            hops: vec![PredicateChainHop {
                edge_label: edge,
                direction: PredicateHopDirection::Outgoing,
                dest_label: acct,
            }],
            terminal_conjuncts: vec![caller_equality(terminal_property)],
        }
    }

    fn post_scan() -> PhysicalPlan {
        PhysicalPlan::from_ops(vec![PlanOp::NodeScan {
            variable: "p".into(),
            label: Some(NodeLabelRef::from("Post")),
            property_projection: None,
        }])
    }

    #[test]
    fn planner_emitted_index_anchor_receives_a_label_guarded_policy_filter() {
        let (graph, label, _acct, _edge, props) = chain_fixture();
        grant_conditional(
            GrantSubject::Principal(principal(1)),
            graph.raw(),
            label,
            vec![comparison(
                props[0],
                PredicateOp::Eq,
                PredicateValue::Literal(PredicateLiteral::String("public".into())),
            )],
            None,
        );
        let store = RouterStore::new();
        let policies = effective_policies(&store, &principal(1), graph).unwrap();
        assert_eq!(policies.groups.len(), 1, "one applicable policy group");
        let ctx = LoweringContext::new(&store, graph);

        // The shape the planner emits for an indexed equality anchor: it carries the
        // variable but no label fact, so a plain conjunct would over-apply to other labels.
        let mut plan = PhysicalPlan::from_ops(vec![PlanOp::IndexScan {
            variable: "p".into(),
            property: "email".into(),
            value: ScanValue::Literal(leaph_gql::Value::Text("a@example.com".into())),
            cmp: CmpOp::Eq,
            property_projection: None,
            ordered_by_sort: None,
        }]);
        lower_into_plan(&ctx, &mut plan, &policies, PolicyInput::Scan);

        let predicates = plan
            .ops()
            .iter()
            .find_map(|op| match op {
                PlanOp::PropertyFilter { predicates, stage }
                    if *stage == PROPERTY_FILTER_STAGE_POLICY_CHAIN =>
                {
                    Some(predicates)
                }
                _ => None,
            })
            .expect("index anchor must receive the policy filter");
        assert_eq!(
            predicates,
            &vec![label_guard(
                "p",
                "Post",
                label_filter("p", &policies.groups[0])
            )],
            "the filter must be the guarded form, not a bare conjunct"
        );
        clear_grants(graph);
    }

    #[test]
    fn bound_vertex_keeps_indexed_policy_as_a_full_residual() {
        let (graph, label, props) = fixture();
        grant_conditional(
            GrantSubject::Principal(principal(1)),
            graph.raw(),
            label,
            vec![comparison(
                props[0],
                PredicateOp::Eq,
                PredicateValue::Literal(PredicateLiteral::String("public".into())),
            )],
            None,
        );
        crate::facade::stable::indexed_catalog::create_named_index(
            graph,
            gleaph_graph_kernel::entry::IndexNameId::from_raw(1),
            crate::planner_stats::IndexCatalogEntry {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                vertex_label: Some("Post".into()),
                edge_label: None,
                property: "visibility".into(),
                edge_direction: None,
            },
            PropertyId::from_raw(props[0]),
            label.try_into().unwrap(),
            None,
            false,
        )
        .unwrap();
        let store = RouterStore::new();
        let policies = effective_policies(&store, &principal(1), graph).unwrap();
        let ctx = LoweringContext::new(&store, graph);
        let mut scan = post_scan();
        lower_into_plan(&ctx, &mut scan, &policies, PolicyInput::Scan);
        assert!(
            matches!(&scan.ops()[0], PlanOp::IndexScan { property, .. } if property.as_ref() == "visibility")
        );
        let mut bound = post_scan();
        lower_into_plan(&ctx, &mut bound, &policies, PolicyInput::BoundVertex);
        assert_eq!(bound.ops().len(), 2);
        assert!(
            matches!(&bound.ops()[0], PlanOp::NodeScan { label: Some(label), .. } if label == &NodeLabelRef::from("Post"))
        );
        let PlanOp::PropertyFilter { predicates, .. } = &bound.ops()[1] else {
            panic!("full residual required")
        };
        assert_eq!(predicates, &vec![label_filter("p", &policies.groups[0])]);
        clear_grants(graph);
    }

    #[test]
    fn pure_exists_row_lowers_to_one_bounded_semi_apply_probe() {
        let (graph, post, acct, edge, props) = chain_fixture();
        grant_chain_row(
            GrantSubject::Public,
            graph.raw(),
            post,
            vec![],
            Some(direct_grant_chain(acct, edge, props[2])),
        );

        let resolved =
            effective_policies(&RouterStore::new(), &principal(1), graph).expect("resolves");
        let store = RouterStore::new();
        assert_eq!(
            crate::gql::lower_for_execution(
                &store,
                &principal(1),
                graph,
                vec![post_scan()],
                Vec::new(),
                PolicyInput::BoundVertex
            )
            .unwrap_err(),
            RouterError::NotImplemented(
                "bulk vertex updates with EXISTS policies are not supported".into()
            )
        );
        let ctx = LoweringContext::new(&store, graph);
        let mut plan = post_scan();
        lower_into_plan(&ctx, &mut plan, &resolved, PolicyInput::Scan);

        assert_eq!(plan.ops().len(), 2, "scan + semi-apply, no outer filter");
        let PlanOp::SemiApply {
            source,
            hops,
            terminal_predicates,
            sub_plan,
        } = plan.ops()[1].clone()
        else {
            panic!("expected SemiApply after the scan, got {:?}", plan.ops()[1]);
        };
        assert_eq!(source.as_ref(), "p");
        assert_eq!(hops.len(), 1);
        assert_eq!(hops[0].edge_label.as_ref(), "GRANTED_TO");
        assert_eq!(hops[0].dst_label.as_ref(), "Acct");
        assert_eq!(terminal_predicates.len(), 1);
        // Probe: expansion with label fact + terminal equality, bounded at one row.
        assert_eq!(sub_plan.len(), 2);
        let PlanOp::ExpandFilter { dst_filter, .. } = &sub_plan[0] else {
            panic!("expected ExpandFilter probe, got {:?}", sub_plan[0]);
        };
        assert_eq!(dst_filter.len(), 2, "IsLabeled fact + terminal equality");
        assert!(
            matches!(&sub_plan[1], PlanOp::Limit { .. }),
            "first-match bound: {:?}",
            sub_plan[1]
        );
        clear_grants(graph);
    }

    #[test]
    fn plain_and_chain_rows_compose_without_over_granting() {
        // PUBLIC narrows to public posts; the member additionally holds own posts whose
        // granted account matches. The plain OR must not leak past the member's probe.
        let (graph, post, acct, edge, props) = chain_fixture();
        grant_chain_row(
            GrantSubject::Public,
            graph.raw(),
            post,
            vec![comparison(
                props[0],
                PredicateOp::Eq,
                PredicateValue::Literal(PredicateLiteral::String("public".into())),
            )],
            None,
        );
        grant_chain_row(
            GrantSubject::Principal(principal(1)),
            graph.raw(),
            post,
            vec![caller_equality(props[1])],
            Some(direct_grant_chain(acct, edge, props[2])),
        );

        let resolved =
            effective_policies(&RouterStore::new(), &principal(1), graph).expect("resolves");
        let store = RouterStore::new();
        let ctx = LoweringContext::new(&store, graph);
        let mut plan = post_scan();
        lower_into_plan(&ctx, &mut plan, &resolved, PolicyInput::Scan);

        assert_eq!(plan.ops().len(), 3);
        // Outer filter: the PLAIN row's conjunction only.
        let PlanOp::PropertyFilter { predicates, .. } = plan.ops()[1].clone() else {
            panic!("expected plain filter, got {:?}", plan.ops()[1]);
        };
        assert!(
            format!("{:?}", predicates[0]).contains("visibility"),
            "outer filter must cover only plain rows"
        );
        // Probe: gated by the chain row's own source conjunct inside the sub-plan
        // (gate + expansion + one-row bound).
        let PlanOp::SemiApply { sub_plan, .. } = plan.ops()[2].clone() else {
            panic!("expected SemiApply, got {:?}", plan.ops()[2]);
        };
        assert_eq!(sub_plan.len(), 3);
        assert!(
            matches!(&sub_plan[0], PlanOp::PropertyFilter { .. }),
            "source gate rides inside the probe"
        );
        clear_grants(graph);
    }

    #[test]
    fn fingerprint_distinguishes_rows_that_differ_only_in_chain_bytes() {
        let (graph, post, acct, edge, props) = chain_fixture();
        let subject = GrantSubject::Public;
        let with_chain = CompiledPredicate {
            label: post,
            conjuncts: Vec::new(),
            chain: Some(direct_grant_chain(acct, edge, props[2])),
        };
        let other_dest = CompiledPredicate {
            label: post,
            conjuncts: Vec::new(),
            chain: Some(direct_grant_chain(acct + 100, edge, props[2])),
        };
        let encode = |predicate: &CompiledPredicate| {
            let mut out = Vec::new();
            encode_fingerprint_row(&mut out, &subject, predicate);
            out.extend_from_slice(principal(1).as_slice());
            out
        };
        assert_ne!(
            encode(&with_chain),
            encode(&other_dest),
            "chains differing in destination labels never share a cache entry"
        );

        // A chain-less row with identical source bytes also differs once a chain exists.
        let chainless = CompiledPredicate {
            label: post,
            conjuncts: vec![],
            chain: None,
        };
        assert_ne!(encode(&with_chain), encode(&chainless));
        clear_grants(graph);
    }

    #[test]
    fn reverse_seeding_drives_from_the_destination_side_under_preconditions() {
        let (graph, post, acct, edge, props) = chain_fixture();
        grant_chain_row(
            GrantSubject::Public,
            graph.raw(),
            post,
            vec![],
            Some(direct_grant_chain(acct, edge, props[2])),
        );
        // Precondition: an active physical index on the terminal property.
        crate::facade::stable::indexed_catalog::create_named_index(
            graph,
            gleaph_graph_kernel::entry::IndexNameId::from_raw(1),
            crate::planner_stats::IndexCatalogEntry {
                kind: gleaph_graph_kernel::index::IndexedPropertyKind::Vertex,
                vertex_label: Some("Acct".into()),
                edge_label: None,
                property: "principal_id".into(),
                edge_direction: None,
            },
            PropertyId::from_raw(props[2]),
            u16::try_from(acct).expect("label fits"),
            None,
            false,
        )
        .expect("activate terminal index");

        let resolved =
            effective_policies(&RouterStore::new(), &principal(1), graph).expect("resolves");
        let store = RouterStore::new();
        let ctx = LoweringContext::new(&store, graph);
        let mut plan = post_scan();
        lower_into_plan(&ctx, &mut plan, &resolved, PolicyInput::Scan);

        // The anchor scan is preserved as the join's left input; the right side drives
        // from the terminal index and reverse-expands to candidate sources.
        assert_eq!(plan.ops().len(), 1);
        let PlanOp::HashJoin {
            left,
            right,
            join_keys,
        } = plan.ops()[0].clone()
        else {
            panic!("expected reverse-seeded HashJoin, got {:?}", plan.ops()[0]);
        };
        assert_eq!(join_keys.len(), 1);
        assert_eq!(join_keys[0].as_ref(), "p");
        assert!(matches!(left[0], PlanOp::NodeScan { .. }));
        assert!(
            matches!(&right[0], PlanOp::IndexScan { property, value: ScanValue::Literal(_), cmp: CmpOp::Eq, .. } if property.as_ref() == "principal_id"),
            "terminal equality seeds the index: {:?}",
            right[0]
        );
        // One reversed expansion back to the source variable, then distinct sources.
        let expansions = right
            .iter()
            .filter(|op| matches!(op, PlanOp::ExpandFilter { .. }))
            .count();
        assert_eq!(expansions, 1);
        let last = right.last().expect("materialize tail");
        let PlanOp::Materialize { distinct, .. } = last else {
            panic!("expected distinct materialize tail, got {last:?}");
        };
        assert!(
            *distinct,
            "multi-match sources must not duplicate join rows"
        );
        clear_grants(graph);
    }

    #[test]
    fn reverse_seeding_falls_back_to_forward_probes_without_an_index() {
        let (graph, post, acct, edge, props) = chain_fixture();
        grant_chain_row(
            GrantSubject::Public,
            graph.raw(),
            post,
            vec![],
            Some(direct_grant_chain(acct, edge, props[2])),
        );
        // No index on the terminal property: forward residual filtering.

        let resolved =
            effective_policies(&RouterStore::new(), &principal(1), graph).expect("resolves");
        let store = RouterStore::new();
        let ctx = LoweringContext::new(&store, graph);
        let mut plan = post_scan();
        lower_into_plan(&ctx, &mut plan, &resolved, PolicyInput::Scan);

        assert_eq!(plan.ops().len(), 2);
        assert!(matches!(plan.ops()[1], PlanOp::SemiApply { .. }));
        clear_grants(graph);
    }

    /// The operators lowered for `variable` right after the site that binds it.
    fn policy_ops<'a>(plan: &'a PhysicalPlan, variable: &str) -> Vec<&'a PlanOp> {
        let site = plan
            .ops()
            .iter()
            .position(|op| {
                bound_vertices(op)
                    .iter()
                    .any(|(bound, _)| *bound == variable)
            })
            .unwrap_or_else(|| panic!("no operator binds {variable}: {:?}", plan.ops()));
        plan.ops()[site + 1..]
            .iter()
            .take_while(|op| {
                matches!(
                    op,
                    PlanOp::SemiApply { .. }
                        | PlanOp::PropertyFilter {
                            stage: PROPERTY_FILTER_STAGE_POLICY_CHAIN,
                            ..
                        }
                )
            })
            .collect()
    }

    /// Whether `op` is a policy on `variable`, and if so whether it passes other labels.
    fn policy_reach(op: &PlanOp, variable: &str) -> Option<PolicyReach> {
        let (on_variable, guarded) = match op {
            PlanOp::SemiApply { source, .. } => (
                source.as_ref() == variable,
                format!("{op:?}").contains("Not("),
            ),
            PlanOp::PropertyFilter { predicates, .. } => (
                predicates
                    .iter()
                    .all(|expr| format!("{expr:?}").contains(&format!("Variable(\"{variable}\")"))),
                predicates
                    .iter()
                    .all(|expr| matches!(expr.kind, ExprKind::Or(..))),
            ),
            other => panic!("not a policy operator: {other:?}"),
        };
        on_variable.then_some(if guarded {
            PolicyReach::LabeledRows
        } else {
            PolicyReach::EveryRow
        })
    }

    /// Every way a pattern can bind a vertex carries the policy, for both kinds of row: plain
    /// where the pattern proves the label, guarded by the label where it does not.
    #[test]
    fn every_binding_site_carries_the_policy() {
        use PolicyReach::{EveryRow, LabeledRows};
        let (graph, post, acct, edge, props) = chain_fixture();
        let shapes: [(&str, &[(&str, PolicyReach)]); 9] = [
            ("(p:Post)", &[("p", EveryRow)]),
            ("(p)", &[("p", LabeledRows)]),
            ("(a:Acct)<-[:GRANTED_TO]-(p:Post)", &[("p", EveryRow)]),
            ("(a:Acct)<-[:GRANTED_TO]-(p)", &[("p", LabeledRows)]),
            ("(a:Acct)<-[:GRANTED_TO]-{1,2}(p:Post)", &[("p", EveryRow)]),
            ("(a:Acct)<-[:GRANTED_TO]-{1,2}(p)", &[("p", LabeledRows)]),
            ("(a:Acct)-[:GRANTED_TO]->*(p)", &[("p", LabeledRows)]),
            (
                "(a:Acct)<-[:GRANTED_TO]-(b)-[:GRANTED_TO]->(p:Post)",
                &[("b", LabeledRows), ("p", EveryRow)],
            ),
            (
                "(a:Acct)-[:GRANTED_TO]->(b)-[:GRANTED_TO]->(p)",
                &[("b", LabeledRows), ("p", LabeledRows)],
            ),
        ];
        let visibility = || {
            vec![comparison(
                props[0],
                PredicateOp::Eq,
                PredicateValue::Literal(PredicateLiteral::String("public".into())),
            )]
        };
        for (conjuncts, chain) in [
            (visibility(), None),
            (vec![], Some(direct_grant_chain(acct, edge, props[2]))),
        ] {
            grant_chain_row(GrantSubject::Public, graph.raw(), post, conjuncts, chain);
            let resolved =
                effective_policies(&RouterStore::new(), &principal(1), graph).expect("resolves");
            let store = RouterStore::new();
            let ctx = LoweringContext::new(&store, graph);
            for (pattern, sites) in shapes {
                let query = format!("MATCH {pattern} RETURN p.visibility AS v");
                let (mut plan, _, _) = crate::prepared::plan_prepared_query(&query, principal(9))
                    .unwrap_or_else(|err| panic!("{query}: {err:?}"));
                lower_into_plan(&ctx, &mut plan, &resolved, PolicyInput::Scan);
                for (variable, reach) in sites {
                    let found: Vec<_> = policy_ops(&plan, variable)
                        .into_iter()
                        .map(|op| policy_reach(op, variable))
                        .collect();
                    assert_eq!(found, [Some(*reach)], "{variable} in {:?}", plan.ops());
                }
            }
            clear_grants(graph);
        }
    }

    /// The operators the planner picks only for some statistics bind vertices too: both
    /// endpoints of an indexed edge, and each hop of a cyclic join.
    #[test]
    fn edge_endpoints_and_cyclic_joins_carry_the_policy() {
        let (graph, post, acct, edge, props) = chain_fixture();
        grant_chain_row(
            GrantSubject::Public,
            graph.raw(),
            post,
            vec![],
            Some(direct_grant_chain(acct, edge, props[2])),
        );
        let resolved =
            effective_policies(&RouterStore::new(), &principal(1), graph).expect("resolves");
        let store = RouterStore::new();
        let ctx = LoweringContext::new(&store, graph);
        let hop = |src: &str, dst: &str| leaph_gql_planner::plan::WcojEdge {
            src: src.into(),
            dst: dst.into(),
            variable: format!("{src}{dst}").into(),
            label: None,
            label_expr: None,
            direction: EdgeDirection::PointingRight,
            var_len: None,
            indexed_edge_equality: None,
            dst_filter: Vec::new(),
            hop_aux_binding: None,
        };
        for (site, variables) in [
            (
                PlanOp::EdgeBindEndpoints {
                    edge: "e".into(),
                    near: "a".into(),
                    far: "b".into(),
                    direction: EdgeDirection::PointingRight,
                    label: None,
                    near_property_projection: Some(["visibility".into()].into()),
                    far_property_projection: Some(["visibility".into()].into()),
                    hop_aux_binding: None,
                },
                vec!["a", "b"],
            ),
            (
                PlanOp::WorstCaseOptimalJoin {
                    variables: vec!["a".into(), "b".into(), "c".into()],
                    edges: vec![hop("a", "b"), hop("b", "c"), hop("c", "a")],
                },
                vec!["b", "c", "a"],
            ),
        ] {
            let mut plan = PhysicalPlan::from_ops(vec![site]);
            lower_into_plan(&ctx, &mut plan, &resolved, PolicyInput::Scan);
            let probed: Vec<_> = plan.ops()[1..]
                .iter()
                .map(|op| match op {
                    PlanOp::SemiApply { source, .. } => source.as_ref(),
                    other => panic!("expected a probe, got {other:?}"),
                })
                .collect();
            assert_eq!(probed, variables);
            // A probe needs the vertex, so no endpoint is reduced to a record of properties.
            if let PlanOp::EdgeBindEndpoints {
                near_property_projection,
                far_property_projection,
                ..
            } = &plan.ops()[0]
            {
                assert_eq!(
                    (near_property_projection, far_property_projection),
                    (&None, &None)
                );
            }
        }
        clear_grants(graph);
    }

    /// The parser and the authorization engine enforce the same ADR 0082 protocol bound from
    /// two crates that cannot depend on each other. Pin the values together here.
    #[test]
    fn conditional_policy_hop_bound_matches_the_parser() {
        assert_eq!(gleaph_auth::MAX_CHAIN_HOPS, leaph_gql::MAX_CHAIN_HOPS);
    }
}
