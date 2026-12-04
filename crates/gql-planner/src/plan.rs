//! Physical plan types for the GQL planner.
//!
//! A [`PhysicalPlan`] represents a sequence of [`PlanOp`] operators that an
//! executor can walk to evaluate a GQL query. The planner produces these from
//! the parsed AST; the executor (in a separate crate) consumes them.
//!
//! ## Property projection and DML
//!
//! Expand / scan operators may carry `property_projection` lists so the executor hydrates only the
//! properties needed by `RETURN` and downstream expressions; see
//! [`crate::property_projection::apply_node_property_projections`].
//!
//! [`PhysicalPlan::has_dml`] is true when any operator in the plan (including nested sub-plans under
//! joins, `OPTIONAL MATCH`, `USE GRAPH`, etc.) is graph-mutating. Executors use it to decide whether a
//! terminal `GraphWrite::flush` is needed after the plan.

use std::collections::BTreeMap;
use std::fmt;
use std::ops::Deref;
use std::rc::Rc;

pub use gleaph_gql::ast::CmpOp;
use gleaph_gql::ast::{AggregateFunc, Expr, ExprKind, LetBinding, OrderByClause};
pub use gleaph_gql::type_check::DmlDiagnostic as PlannerDiagnostic;
pub use gleaph_gql::type_check::TypeDiagnostic;
use gleaph_gql::types::{EdgeDirection, LabelExpr};

/// Cheaply-cloneable string type for identifiers (variable names, labels, properties, etc.).
pub type Str = Rc<str>;

/// `PlanOp::PropertyFilter::stage` value marking a filter the Router's authorization lowering
/// inserted ([ADR 0092] chain-survivor receipts). The graph executor evaluates chain-stage
/// filters that reference only the SEARCH binding per dispatched candidate seed at the
/// `PlanOp::Search` stage — early seed rejection plus the per-shard `chain_survivors`
/// count — while user-authored filters (stage 0) never participate in the receipt.
pub const PROPERTY_FILTER_STAGE_POLICY_CHAIN: usize = usize::MAX;

/// A node-label reference in a physical plan.
///
/// This is intentionally a planner-generic name wrapper, not a backend label id.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeLabelRef {
    /// The label name as written in the query.
    pub name: Str,
}

impl NodeLabelRef {
    /// Wraps a node label name.
    pub fn new(name: impl Into<Str>) -> Self {
        Self { name: name.into() }
    }
}

impl AsRef<str> for NodeLabelRef {
    fn as_ref(&self) -> &str {
        &self.name
    }
}

impl Deref for NodeLabelRef {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.name
    }
}

impl fmt::Display for NodeLabelRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.name.fmt(f)
    }
}

impl From<&str> for NodeLabelRef {
    fn from(value: &str) -> Self {
        Self::new(Str::from(value))
    }
}

impl From<String> for NodeLabelRef {
    fn from(value: String) -> Self {
        Self::new(Str::from(value))
    }
}

impl From<Str> for NodeLabelRef {
    fn from(value: Str) -> Self {
        Self::new(value)
    }
}

/// An edge-label reference in a physical plan.
///
/// This is intentionally a planner-generic name wrapper, not a backend label id.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EdgeLabelRef {
    /// The label name as written in the query.
    pub name: Str,
}

impl EdgeLabelRef {
    /// Wraps an edge label name.
    pub fn new(name: impl Into<Str>) -> Self {
        Self { name: name.into() }
    }
}

impl AsRef<str> for EdgeLabelRef {
    fn as_ref(&self) -> &str {
        &self.name
    }
}

impl Deref for EdgeLabelRef {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.name
    }
}

impl fmt::Display for EdgeLabelRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.name.fmt(f)
    }
}

impl From<&str> for EdgeLabelRef {
    fn from(value: &str) -> Self {
        Self::new(Str::from(value))
    }
}

impl From<String> for EdgeLabelRef {
    fn from(value: String) -> Self {
        Self::new(Str::from(value))
    }
}

impl From<Str> for EdgeLabelRef {
    fn from(value: Str) -> Self {
        Self::new(value)
    }
}

/// How a plan uses a label: only reads it, or may create it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LabelUseIntent {
    /// The plan only matches or removes the label; it must already exist to match anything.
    ReadExisting,
    /// The plan writes the label (`INSERT`, `SET v IS Label`), so the catalog must create it if
    /// missing.
    CreateIfMissing,
}

/// Node and edge label names a plan references, each with its strongest use.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlanLabelUses {
    /// Node labels by name; `CreateIfMissing` wins over `ReadExisting`.
    pub node_labels: BTreeMap<Str, LabelUseIntent>,
    /// Edge labels by name; `CreateIfMissing` wins over `ReadExisting`.
    pub edge_labels: BTreeMap<Str, LabelUseIntent>,
}

impl PlanLabelUses {
    fn add_node(&mut self, label: &NodeLabelRef, intent: LabelUseIntent) {
        merge_label_intent(&mut self.node_labels, label.name.clone(), intent);
    }

    fn add_edge(&mut self, label: &EdgeLabelRef, intent: LabelUseIntent) {
        merge_label_intent(&mut self.edge_labels, label.name.clone(), intent);
    }
}

/// How a plan uses a property name: only reads it, or may create it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PropertyUseIntent {
    /// The plan only reads or removes the property.
    ReadExisting,
    /// The plan writes the property (`INSERT` or `SET`), so the catalog must create it if missing.
    CreateIfMissing,
}

/// Property names a plan references, each with its strongest use.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlanPropertyUses {
    /// Properties by top-level name; `CreateIfMissing` wins over `ReadExisting`.
    pub properties: BTreeMap<Str, PropertyUseIntent>,
}

impl PlanPropertyUses {
    fn add_property(&mut self, name: &Str, intent: PropertyUseIntent) {
        merge_property_intent(&mut self.properties, name.clone(), intent);
    }
}

fn merge_property_intent(
    properties: &mut BTreeMap<Str, PropertyUseIntent>,
    name: Str,
    intent: PropertyUseIntent,
) {
    properties
        .entry(name)
        .and_modify(|existing| {
            if intent == PropertyUseIntent::CreateIfMissing {
                *existing = intent;
            }
        })
        .or_insert(intent);
}

fn merge_label_intent(
    labels: &mut BTreeMap<Str, LabelUseIntent>,
    name: Str,
    intent: LabelUseIntent,
) {
    labels
        .entry(name)
        .and_modify(|existing| {
            if intent == LabelUseIntent::CreateIfMissing {
                *existing = intent;
            }
        })
        .or_insert(intent);
}

/// Variable import scope for an inline procedure call.
#[derive(Clone, Debug)]
pub enum InlineProcedureScope {
    /// No scope clause was written; the full outer scope is visible.
    ImplicitAll,
    /// A scope clause was written; only these variables are visible.
    Explicit(Vec<Str>),
}

impl InlineProcedureScope {
    /// Returns the explicitly imported variables, if a scope clause was written.
    #[must_use]
    pub fn explicit_vars(&self) -> Option<&[Str]> {
        match self {
            Self::ImplicitAll => None,
            Self::Explicit(vars) => Some(vars),
        }
    }
}

// ════════════════════════════════════════════════════════════════════════════════
// PhysicalPlan
// ════════════════════════════════════════════════════════════════════════════════

/// A physical query plan: an ordered sequence of operators plus annotations.
#[derive(Clone, Debug, Default)]
pub struct PhysicalPlan {
    /// Operators in execution order.
    pub(crate) ops: Vec<PlanOp>,
    /// Language/type diagnostics associated with this plan.
    pub(crate) diagnostics: PlanDiagnostics,
    /// Metadata produced during planning (cost estimates, anchor info, etc.).
    pub(crate) annotations: PlanAnnotations,
    /// Final RETURN / WITH column layout for result hydration.
    pub(crate) output: crate::output_schema::OutputSchema,
    /// Dense variable slots for executor row storage.
    pub(crate) binding_layout: crate::binding_layout::BindingLayout,
}

impl PhysicalPlan {
    /// Operators in execution order.
    #[inline]
    #[must_use]
    pub fn ops(&self) -> &[PlanOp] {
        &self.ops
    }

    /// Mutable operators, for passes that rewrite the plan in place.
    #[inline]
    pub fn ops_mut(&mut self) -> &mut Vec<PlanOp> {
        &mut self.ops
    }

    /// Language/type diagnostics associated with this plan.
    #[inline]
    #[must_use]
    pub fn diagnostics(&self) -> &PlanDiagnostics {
        &self.diagnostics
    }

    /// Planner metadata (cost, anchor info, optimizer counters).
    #[inline]
    #[must_use]
    pub fn annotations(&self) -> &PlanAnnotations {
        &self.annotations
    }

    /// Mutable planner metadata.
    #[inline]
    pub fn annotations_mut(&mut self) -> &mut PlanAnnotations {
        &mut self.annotations
    }

    /// Final RETURN / WITH column layout.
    #[inline]
    #[must_use]
    pub fn output(&self) -> &crate::output_schema::OutputSchema {
        &self.output
    }

    /// Dense variable slots for executor row storage.
    #[inline]
    #[must_use]
    pub fn binding_layout(&self) -> &crate::binding_layout::BindingLayout {
        &self.binding_layout
    }

    /// Attach diagnostics to an otherwise canonical plan (output/layout stay derived).
    #[must_use]
    pub fn with_diagnostics(mut self, diagnostics: PlanDiagnostics) -> Self {
        self.diagnostics = diagnostics;
        self
    }

    /// Build a plan from its operator list and the planning metadata that is not
    /// derivable from it. `output` and `binding_layout` are always derived here, so a
    /// caller cannot pair an operator list with a schema that describes a different
    /// plan.
    #[must_use]
    pub fn from_parts(
        ops: Vec<PlanOp>,
        diagnostics: PlanDiagnostics,
        annotations: PlanAnnotations,
    ) -> Self {
        let output = crate::output_schema::derive_output_schema(&ops);
        let binding_layout = crate::binding_layout::derive_binding_layout(&ops);
        Self {
            ops,
            diagnostics,
            annotations,
            output,
            binding_layout,
        }
    }

    /// Build a plan and derive [`crate::output_schema::OutputSchema`] from its ops.
    #[must_use]
    pub fn from_ops(mut ops: Vec<PlanOp>) -> Self {
        let mut annotations = PlanAnnotations::default();
        crate::pushdown::apply_shortest_path_binding_pruning(&mut ops, &mut annotations);
        let output = crate::output_schema::derive_output_schema(&ops);
        let binding_layout = crate::binding_layout::derive_binding_layout(&ops);
        Self {
            ops,
            annotations,
            output,
            binding_layout,
            ..Self::default()
        }
    }

    /// True if any operator in this plan (including nested sub-plans) is DML.
    #[must_use]
    pub fn has_dml(&self) -> bool {
        ops_contain_dml(&self.ops)
    }

    /// True iff this plan creates only brand-new elements: it has at least one `INSERT` and no
    /// operator that reads or binds existing graph state. Such a plan needs no index anchor and
    /// no seeds — every edge endpoint is a freshly inserted vertex — so a router may place the
    /// whole plan on a single shard and execute it there atomically. Returns false for any
    /// read/scan/traversal operator, for non-insert DML (`SET`/`REMOVE`/`DELETE`), and for a plan
    /// with no DML at all.
    #[must_use]
    pub fn is_pure_insert(&self) -> bool {
        ops_are_pure_insert(&self.ops)
    }

    /// True iff this plan is a *single-anchor threaded bundle*: it reads existing graph state in
    /// exactly one place — a single leading index/label anchor a router can resolve to a shard set
    /// by index lookup — and every later operator only mutates threaded bindings, inserts new
    /// elements, or reshapes already-bound rows (no second scan, traversal, join, or sub-plan that
    /// reaches back into the graph). Such a bundle performs no cross-shard reads, so when its
    /// anchor resolves to a single shard the whole (possibly multi-statement) program can run there
    /// atomically (ADR 0029: one leading anchor on a single shard). Returns false for pure
    /// reads (no DML), anchorless plans, and any plan with a non-leading existing-state read.
    pub fn is_single_anchor_threaded_bundle(&self) -> bool {
        match self.ops.split_first() {
            Some((first, rest)) => {
                op_is_seedable_anchor(first)
                    && self.has_dml()
                    && !rest.iter().any(op_reads_existing_graph)
            }
            None => false,
        }
    }

    /// Remote `USE GRAPH` pushdown analysis for each focused graph the plan encountered.
    #[must_use]
    pub fn use_graph_pushdown(&self) -> &[UseGraphPushdownInfo] {
        &self.annotations.optimizer.use_graph_pushdown
    }

    /// Collect node-label and edge-label names referenced by this plan.
    #[must_use]
    pub fn label_uses(&self) -> PlanLabelUses {
        let mut uses = PlanLabelUses::default();
        collect_label_uses_in_ops(&self.ops, &mut uses);
        uses
    }

    /// Collect property names referenced by this plan.
    #[must_use]
    pub fn property_uses(&self) -> PlanPropertyUses {
        let mut uses = PlanPropertyUses::default();
        collect_property_uses_in_ops(&self.ops, &mut uses);
        uses
    }
}

/// Language and type diagnostics collected while planning.
#[derive(Clone, Debug, Default)]
pub struct PlanDiagnostics {
    /// Fatal DML issues that make execution invalid.
    pub dml_errors: Vec<PlannerDiagnostic>,
    /// Non-fatal DML issues.
    pub dml_warnings: Vec<PlannerDiagnostic>,
    /// Non-DML language diagnostics from type checking.
    pub type_warnings: Vec<TypeDiagnostic>,
}

/// Counts and estimates taken from a plan, for reporting without walking the plan.
#[derive(Clone, Debug, Default)]
pub struct PlanSummary {
    /// Estimated result row count, if the cost model produced one.
    pub estimated_rows: Option<f64>,
    /// Estimated total cost (arbitrary unit), if the cost model produced one.
    pub estimated_cost: Option<f64>,
    /// True when any operator, including nested sub-plans, mutates the graph.
    pub has_dml: bool,
    /// Number of fatal DML diagnostics.
    pub dml_error_count: usize,
    /// Number of non-fatal DML diagnostics.
    pub dml_warning_count: usize,
    /// Number of non-DML type diagnostics.
    pub type_warning_count: usize,
}

impl PlanSummary {
    /// Summarizes `plan`.
    #[must_use]
    pub fn from_plan(plan: &PhysicalPlan) -> Self {
        Self {
            estimated_rows: plan.annotations.optimizer.estimated_rows,
            estimated_cost: plan.annotations.optimizer.estimated_cost,
            has_dml: plan.has_dml(),
            dml_error_count: plan.diagnostics.dml_errors.len(),
            dml_warning_count: plan.diagnostics.dml_warnings.len(),
            type_warning_count: plan.diagnostics.type_warnings.len(),
        }
    }
}

/// Returns `true` if the plan (including nested sub-plans) contains any `PlanOp::Search`.
#[must_use]
pub fn plan_contains_search(plan: &PhysicalPlan) -> bool {
    ops_contain_search(&plan.ops)
}

fn ops_contain_search(ops: &[PlanOp]) -> bool {
    ops.iter().any(|op| match op {
        PlanOp::Search { .. } => true,
        PlanOp::HashJoin { left, right, .. } => {
            ops_contain_search(left) || ops_contain_search(right)
        }
        PlanOp::CartesianProduct { left, right } => {
            ops_contain_search(left) || ops_contain_search(right)
        }
        PlanOp::SetOperation { right, .. } => ops_contain_search(&right.ops),
        PlanOp::OptionalMatch { sub_plan } => ops_contain_search(sub_plan),
        PlanOp::SemiApply { sub_plan, .. } => ops_contain_search(sub_plan),
        PlanOp::InlineProcedureCall { sub_plan, .. } => ops_contain_search(&sub_plan.ops),
        PlanOp::UseGraph {
            sub_plan: Some(sp), ..
        } => ops_contain_search(sp),
        _ => false,
    })
}

// ════════════════════════════════════════════════════════════════════════════════
// PlanOp
// ════════════════════════════════════════════════════════════════════════════════

/// A single operator in the physical plan.
#[derive(Clone, Debug)]
pub enum PlanOp {
    // ──── Scan ────
    /// Full or label-filtered vertex scan.
    NodeScan {
        /// Variable bound to each scanned vertex.
        variable: Str,
        /// Optional label constraint (only vertices with this label).
        label: Option<NodeLabelRef>,
        /// When set, only these property keys are hydrated on each bound vertex record.
        /// `None` retains full property maps (legacy path).
        property_projection: Option<Rc<[Str]>>,
    },

    /// Equality or range scan on an indexed vertex property.
    ///
    /// `ordered_by_sort` records ordered-delivery intent: when set, the scan's
    /// bound rows arrive in ascending encoded-key order of that property, so downstream
    /// `Sort` may be elided and `TopK` may stop at its tie-group boundary. The planner
    /// sets it only after proving the full eligibility contract in
    /// [`crate::ordered_delivery`]; every other producer must leave it `None`.
    IndexScan {
        /// Variable bound to each matching vertex.
        variable: Str,
        /// The indexed vertex property.
        property: Str,
        /// The probe: a literal, a parameter, an `IN` list or a text prefix.
        value: ScanValue,
        /// How the property compares with `value`: `Eq` for a point probe and also for an `InList` or
        /// `TextPrefix` value (executors reject those with any other `cmp`); otherwise a one-sided
        /// range bound.
        cmp: CmpOp,
        /// When set, only these property keys are hydrated on each bound vertex record.
        property_projection: Option<Rc<[Str]>>,
        /// Property the bound rows arrive in ascending order of (see above); `None` for no order promise.
        ordered_by_sort: Option<Str>,
    },

    /// Ordered scan on an indexed edge property (`Eq` equality or a one-sided range bound).
    /// Non-`Eq` bounds carry the original comparison so the executor can derive the
    /// comparison-domain interval and the Router can lower an edge range seed anchor.
    EdgeIndexScan {
        /// Variable bound to each matching edge.
        variable: Str,
        /// The indexed edge property.
        property: Str,
        /// The probe value.
        value: ScanValue,
        /// `Eq` for an equality probe and also for an `InList` or `TextPrefix` value (executors
        /// reject those with any other `cmp`); otherwise a one-sided range bound.
        cmp: CmpOp,
        /// When set, only these property keys are hydrated on each bound edge record.
        property_projection: Option<Rc<[Str]>>,
    },

    /// After [`PlanOp::EdgeIndexScan`], bind the path endpoint nodes from the edge
    /// record (`src` / `dst`) consistent with pattern [`EdgeDirection`] (same as [`PlanOp::Expand`]).
    EdgeBindEndpoints {
        /// Edge variable bound by the preceding [`PlanOp::EdgeIndexScan`].
        edge: Str,
        /// Node variable written before the edge in the pattern.
        near: Str,
        /// Node variable written after the edge in the pattern.
        far: Str,
        /// Edge direction as written, from `near` to `far`.
        direction: EdgeDirection,
        /// When set, rows whose edge label does not match are dropped.
        label: Option<EdgeLabelRef>,
        /// When set, only these property keys are hydrated on the `near` vertex.
        near_property_projection: Option<Rc<[Str]>>,
        /// When set, only these property keys are hydrated on the `far` vertex.
        far_property_projection: Option<Rc<[Str]>>,
        /// When set, executor binds hop auxiliary bytes under this name (same semantics as [`PlanOp::Expand::hop_aux_binding`]).
        hop_aux_binding: Option<Str>,
    },

    /// Parameter-based conditional scan: tries index scan if parameter is
    /// non-null, falls back to label/full scan otherwise.
    ConditionalIndexScan {
        /// Index scans to try, each guarded by its parameter being non-null.
        candidates: Vec<ConditionalScanCandidate>,
        /// Fallback label for full scan when all parameters are null.
        fallback_label: Option<NodeLabelRef>,
        /// Variable the fallback scan binds.
        fallback_variable: Str,
        /// When set, only these property keys are hydrated on each bound vertex record.
        property_projection: Option<Rc<[Str]>>,
    },

    /// Full-text relevance scan over a TEXT-indexed vertex property (plan 0297 planner
    /// lowering of the `text_score(prop, query)` contract).
    ///
    /// Binds `variable` to vertices of `label` whose `property` matches the text `query`.
    /// Rows arrive in deterministic `(score DESC, element-key ASC)` order — explicit sort
    /// keys, never `HashMap` iteration — so replicated merges are reproducible. Coverage of
    /// `(label, property)` by a query-visible TEXT index must be confirmed through
    /// [`crate::stats::GraphStats`] before this op is emitted; there is deliberately no
    /// sequential-scan fallback. A lowered `text_score(…)` conjunct never stays residual:
    /// score functions are not row-evaluable outside the scan that produced them, so
    /// unfused uses are rejected at plan validation instead.
    TextScan {
        /// Variable bound to each scanned vertex.
        variable: Str,
        /// Required label constraint (text coverage is declared per label+property).
        label: NodeLabelRef,
        /// The TEXT-indexed vertex property.
        property: Str,
        /// The query: its text (a Text literal or a parameter) and how documents match it.
        query: TextQuery,
        /// Whether the scan filters by a score threshold, delivers the top `k`, or both.
        mode: TextScanMode,
        /// When set, only these property keys are hydrated on each bound vertex record.
        property_projection: Option<Rc<[Str]>>,
    },

    // ──── Filter ────
    /// Apply one or more predicates (from WHERE or inline pattern constraints).
    PropertyFilter {
        /// The conjunctive predicates to evaluate.
        predicates: Vec<Expr>,
        /// Pipeline stage at which this filter is applied (0 = after initial scan).
        stage: usize,
    },

    // ──── Traversal ────
    /// Expand along edges from a source vertex.
    Expand {
        /// Bound vertex variable the expansion starts from.
        src: Str,
        /// Variable bound to each traversed edge.
        edge: Str,
        /// Variable bound to the vertex reached.
        dst: Str,
        /// Edge direction as written in the pattern, read from `src` (the node before the edge) to
        /// `dst`; the planner never flips it. Executors follow `src`'s out-edges for `PointingRight`
        /// and its in-edges for `PointingLeft`.
        direction: EdgeDirection,
        /// Single edge label to follow; `None` for any label or when `label_expr` is set.
        label: Option<EdgeLabelRef>,
        /// General edge label predicate (disjunction, negation, `&`, …). When set, `label` is `None`.
        label_expr: Option<LabelExpr>,
        /// Variable-length expansion bounds (e.g. `*2..5`).
        var_len: Option<VarLenSpec>,
        /// When set, expand by probing an indexed edge-property equality first (then
        /// binding the far endpoint), instead of scanning all incident edges.
        indexed_edge_equality: Option<(Str, ScanValue)>,
        /// When set, fixed-label expand filters by the label's edge inline property bytes.
        edge_inline_property_predicate: Option<EdgeInlinePropertyPredicate>,
        /// When set, fixed-label expand filters by SIMD vector scoring over edge inline property bytes.
        edge_inline_vector_predicate: Option<EdgeInlineVectorPredicate>,
        /// When set, only these property keys are hydrated on each traversed edge.
        edge_property_projection: Option<Rc<[Str]>>,
        /// When set, only these property keys are hydrated on each reached vertex.
        dst_property_projection: Option<Rc<[Str]>>,
        /// Optional variable bound to a **per-hop auxiliary scalar** after each expansion row
        /// (`Value::Bytes`, `Value::Null`, etc.). Semantics are executor/backend-defined (opaque to the planner).
        /// When [`None`], the executor uses its default auxiliary binding name.
        hop_aux_binding: Option<Str>,
        /// When false, the executor skips binding the traversed `edge` variable.
        emit_edge_binding: bool,
        /// When set with [`var_len`](Self::var_len), bind this node variable to the per-hop
        /// **near** endpoint list (GQL group variable from a quantified subpath).
        near_group_var: Option<Str>,
        /// When set with [`var_len`](Self::var_len), bind this node variable to the per-hop
        /// **far** endpoint list (GQL group variable from a quantified subpath).
        far_group_var: Option<Str>,
        /// When set with [`var_len`](Self::var_len), bind this path variable to the traversed path.
        path_var: Option<Str>,
        /// When false, the executor skips materializing [`path_var`](Self::path_var) (if present).
        emit_path_binding: bool,
    },

    /// Fused Expand + property filter on the destination node (`EVFusion`).
    /// Avoids materializing intermediate rows that would be discarded.
    ExpandFilter {
        /// Bound vertex variable the expansion starts from.
        src: Str,
        /// Variable bound to each traversed edge.
        edge: Str,
        /// Variable bound to the vertex reached.
        dst: Str,
        /// Edge direction as written in the pattern, read from `src` (the node before the edge) to
        /// `dst`; the planner never flips it. Executors follow `src`'s out-edges for `PointingRight`
        /// and its in-edges for `PointingLeft`.
        direction: EdgeDirection,
        /// Single edge label to follow; `None` for any label or when `label_expr` is set.
        label: Option<EdgeLabelRef>,
        /// General edge label predicate (same convention as [`PlanOp::Expand`]). When set, `label` is
        /// `None`.
        label_expr: Option<LabelExpr>,
        /// Variable-length expansion bounds (e.g. `*2..5`).
        var_len: Option<VarLenSpec>,
        /// When set, same indexed edge-property path as [`PlanOp::Expand`].
        indexed_edge_equality: Option<(Str, ScanValue)>,
        /// When set, same edge inline property bytes predicate path as [`PlanOp::Expand`].
        edge_inline_property_predicate: Option<EdgeInlinePropertyPredicate>,
        /// When set, same edge inline vector predicate path as [`PlanOp::Expand`].
        edge_inline_vector_predicate: Option<EdgeInlineVectorPredicate>,
        /// Predicates evaluated on the destination node during expansion.
        dst_filter: Vec<Expr>,
        /// When set, only these property keys are hydrated on each traversed edge.
        edge_property_projection: Option<Rc<[Str]>>,
        /// When set, only these property keys are hydrated on each reached vertex.
        dst_property_projection: Option<Rc<[Str]>>,
        /// Same semantics as [`PlanOp::Expand::hop_aux_binding`].
        hop_aux_binding: Option<Str>,
        /// When false, the executor skips binding the traversed `edge` variable.
        emit_edge_binding: bool,
        /// Same semantics as [`PlanOp::Expand::near_group_var`].
        near_group_var: Option<Str>,
        /// Same semantics as [`PlanOp::Expand::far_group_var`].
        far_group_var: Option<Str>,
        /// Same semantics as [`PlanOp::Expand::path_var`].
        path_var: Option<Str>,
        /// Same semantics as [`PlanOp::Expand::emit_path_binding`].
        emit_path_binding: bool,
    },
    ///
    /// `edge` is set to the **last** hop’s edge along each emitted shortest path (or
    /// [`Value::Null`] scalar binding when the path has length zero and `min_hops == 0`).
    ShortestPath {
        /// Variable of the path's start vertex.
        src: Str,
        /// Variable of the path's end vertex.
        dst: Str,
        /// Variable bound to the last hop's edge; a null scalar for a zero-length path.
        edge: Str,
        /// Path variable bound to each emitted path, if the pattern names one.
        path_var: Option<Str>,
        /// When false, the executor skips binding the final-hop `edge` variable.
        emit_edge_binding: bool,
        /// When false, the executor skips materializing `path_var` (if present).
        emit_path_binding: bool,
        /// Which shortest paths to emit, and how many.
        mode: ShortestMode,
        /// Edge direction as written in the pattern, from `src` to `dst`, followed at every hop;
        /// `PointingRight` walks out-edges and `PointingLeft` in-edges.
        direction: EdgeDirection,
        /// Single edge label to follow; `None` for any label or when `label_expr` is set.
        label: Option<EdgeLabelRef>,
        /// General edge label predicate (same convention as [`PlanOp::Expand`]). When set, `label` is `None`.
        label_expr: Option<LabelExpr>,
        /// Hop-count bounds; `None` leaves the length unbounded.
        var_len: Option<VarLenSpec>,
        /// Cost each path is measured by: hop count or a summed per-edge expression.
        cost: ShortestPathCost,
    },

    // ──── GQL-specific (not in gleaph-old) ────
    /// LET bindings: compute and bind intermediate values.
    Let {
        /// The `LET` bindings, evaluated in order.
        bindings: Vec<LetBinding>,
    },

    /// FOR loop: unnest a list into individual rows.
    For {
        /// Variable bound to each list element.
        variable: Str,
        /// Expression producing the list to unnest.
        list: Expr,
        /// Variable bound to each element's position, if `WITH ORDINALITY` / `WITH OFFSET` is written.
        ordinality: Option<Str>,
        /// When true, `ordinality` is 0-based (`WITH OFFSET`); otherwise 1-based (`WITH ORDINALITY`).
        offset_keyword: bool,
    },

    /// Standalone FILTER statement (GQL §14.2).
    Filter {
        /// Rows for which this is not true are dropped.
        condition: Expr,
    },

    /// Search a bound graph variable against a provider. Provider-neutral at this layer;
    /// Router/vector-index lowering is a later slice.
    Search {
        /// Variable searched (`SEARCH <binding> IN (...)`). The planner accepts a node or edge
        /// variable; the graph executor keeps only rows whose binding is a vertex among the hits the
        /// Router resolved from `provider`, and fails on an edge binding.
        binding: Str,
        /// The search provider and its query, limit and filter.
        provider: SearchProviderPlan,
        /// The `SCORE` or `DISTANCE` alias bound on each kept row.
        output: SearchOutputPlan,
    },

    // ──── Procedure calls ────
    /// External procedure call: CALL `proc_name(args)` [YIELD columns].
    CallProcedure {
        /// Qualified procedure name, one part per dotted segment.
        name: Vec<Str>,
        /// Argument expressions, in call order.
        args: Vec<Expr>,
        /// The `YIELD` columns; `None` when no `YIELD` clause is written.
        yield_columns: Option<Vec<YieldColumn>>,
        /// True for `OPTIONAL CALL`: an input row with no procedure result is kept rather than
        /// dropped.
        optional: bool,
    },

    /// Inline procedure call: CALL { <sub-query> }.
    InlineProcedureCall {
        /// Plan of the sub-query in braces.
        sub_plan: Box<PhysicalPlan>,
        /// Outer variables the sub-query can see.
        scope: InlineProcedureScope,
        /// True for `OPTIONAL CALL`: an input row with no sub-query result is kept rather than
        /// dropped.
        optional: bool,
    },

    /// USE GRAPH: switch graph context for a sub-plan or scope the result.
    UseGraph {
        /// Qualified graph name, one part per dotted segment.
        graph_name: Vec<Str>,
        /// Operators run against the graph; `None` for a bare `USE <graph>` that switches the graph for
        /// the following operators.
        sub_plan: Option<Vec<PlanOp>>,
    },

    // ──── Join operators ────
    /// Hash join between two independently computed sub-plans.
    HashJoin {
        /// Operators of the left input.
        left: Vec<PlanOp>,
        /// Operators of the right input.
        right: Vec<PlanOp>,
        /// Variables bound by both inputs; rows join where all of them are equal.
        join_keys: Vec<Str>,
    },

    /// Cartesian product of two independent sub-plans (no shared variables).
    CartesianProduct {
        /// Operators of the left input.
        left: Vec<PlanOp>,
        /// Operators of the right input.
        right: Vec<PlanOp>,
    },

    // ──── Aggregation / Output ────
    /// GROUP BY + aggregate functions.
    Aggregate {
        /// Grouping key expressions; empty aggregates all rows into one group.
        group_by: Vec<Expr>,
        /// Aggregate expressions evaluated per group.
        aggregates: Vec<AggregateSpec>,
    },

    /// RETURN / SELECT projection.
    Project {
        /// Output columns, in order.
        columns: Vec<ProjectColumn>,
        /// True for `RETURN DISTINCT` / `SELECT DISTINCT`: duplicate rows are removed.
        distinct: bool,
    },

    /// ORDER BY sorting.
    Sort {
        /// The sort keys.
        order_by: OrderByClause,
    },

    /// LIMIT / OFFSET row truncation.
    Limit {
        /// Maximum number of rows kept; `None` when only `OFFSET` is written.
        count: Option<Expr>,
        /// Number of leading rows skipped; `None` skips none.
        offset: Option<Expr>,
    },

    /// Set operation combining two sub-plans (UNION, EXCEPT, INTERSECT, OTHERWISE).
    SetOperation {
        /// The set operator and its `ALL` / `DISTINCT` quantifier.
        op: gleaph_gql::ast::SetOp,
        /// Plan of the right branch; the operators before this one form the left branch.
        right: Box<PhysicalPlan>,
    },

    /// Optional match: left-outer-join semantics. If the sub-plan produces no
    /// rows for a given input row, emit the input row with NULLs for the
    /// optional bindings.
    OptionalMatch {
        /// The operators that form the optional sub-plan.
        sub_plan: Vec<PlanOp>,
    },

    /// Correlated semi-join filter ([ADR 0082]). For each input row the sub-plan
    /// runs once with that row's bindings visible (correlation on `source`); the
    /// input row is kept iff the sub-plan yields ≥ 1 match and is emitted unchanged —
    /// never duplicated, never null-padded, never extended with chain bindings.
    ///
    /// The declarative chain (`hops` + `terminal_predicates`) is the shape the lowerer
    /// compiled; `sub_plan` is its executable lowering built from the same chain by a
    /// single construction site. Providers are neutral here: authorization semantics
    /// stay in the embedding system.
    SemiApply {
        /// Variable already bound on every input row where the chain starts.
        source: Str,
        /// Chain shape: 1..=2 hops; the last hop's destination is the terminal.
        hops: Vec<SemiHop>,
        /// AND-composed conjuncts evaluated on the terminal destination vertex.
        terminal_predicates: Vec<Expr>,
        /// The operators forming the per-row existential sub-plan.
        sub_plan: Vec<PlanOp>,
    },

    /// Intersect multiple index scans on the same variable.
    IndexIntersection {
        /// Variable bound to each vertex that matches every scan.
        variable: Str,
        /// The index scans to intersect.
        scans: Vec<IndexScanSpec>,
        /// When set, only these property keys are hydrated on each bound vertex record.
        property_projection: Option<Rc<[Str]>>,
    },

    /// Worst-Case Optimal Join for cyclic patterns (e.g., triangles).
    /// Replaces multiple Expand ops when a cycle is detected.
    WorstCaseOptimalJoin {
        /// Variables forming the cycle (in traversal order).
        variables: Vec<Str>,
        /// Edge specs for each hop in the cycle.
        edges: Vec<WcojEdge>,
    },

    /// `TopK`: fused Sort + Limit. Uses a heap instead of full sort
    /// when ORDER BY ... LIMIT N and k << `input_rows`.
    TopK {
        /// The sort keys.
        order_by: OrderByClause,
        /// Number of rows kept after `offset`.
        k: Expr,
        /// Number of leading sorted rows skipped; `None` skips none.
        offset: Option<Expr>,
    },

    // ──── Binding table shaping ────
    /// Projects the binding table of a graph pattern (GQL 16.3 `<graph pattern binding table>`).
    ///
    /// `MATCH <pattern> YIELD a, b` keeps only the listed row bindings: the pattern's variables the
    /// statement did not name are dropped, so later parts cannot see them and they are not emitted.
    /// The values of the kept bindings are unchanged, so this is a projection, not a re-match.
    KeepBindings {
        /// Row bindings to keep, in the yield clause's order. Empty drops every binding.
        bindings: Vec<Str>,
    },

    // ──── Pipeline boundaries ────
    /// Materialize: pipeline boundary between NEXT-chained statement blocks.
    /// Collects the current result set and re-exposes specified columns.
    /// Analogous to Cypher's WITH or GQL's YIELD between NEXT statements.
    Materialize {
        /// Columns to project/rename at the boundary. Empty = pass all.
        columns: Vec<ProjectColumn>,
        /// True when duplicate rows are removed at the boundary.
        distinct: bool,
    },

    // ──── DML (Data Modification) ────
    /// Insert a new vertex with labels and properties.
    InsertVertex {
        /// Variable bound to the new vertex, if the pattern names one.
        variable: Option<Str>,
        /// Labels the new vertex carries.
        labels: Vec<NodeLabelRef>,
        /// Properties set on the new vertex.
        properties: Vec<PropertyAssignment>,
    },

    /// Insert a new edge between two vertices.
    InsertEdge {
        /// Variable bound to the new edge, if the pattern names one.
        variable: Option<Str>,
        /// Variable of the endpoint written before the edge in the pattern.
        src: Str,
        /// Variable of the endpoint written after the edge in the pattern.
        dst: Str,
        /// Edge direction as written, from `src` to `dst`.
        direction: EdgeDirection,
        /// Labels the new edge carries.
        labels: Vec<EdgeLabelRef>,
        /// Properties set on the new edge.
        properties: Vec<PropertyAssignment>,
    },

    /// Set properties or labels on bound variables.
    SetProperties {
        /// The assignments, in source order.
        items: Vec<SetPlanItem>,
    },

    /// Remove properties or labels from bound variables.
    RemoveProperties {
        /// The removals, in source order.
        items: Vec<RemovePlanItem>,
    },

    /// Delete a vertex (NODETACH — must have no edges).
    DeleteVertex {
        /// Variable bound to the vertex to delete.
        variable: Str,
    },

    /// Delete a vertex and all its connected edges (DETACH DELETE).
    DetachDeleteVertex {
        /// Variable bound to the vertex to delete.
        variable: Str,
    },

    /// Delete an edge.
    DeleteEdge {
        /// Variable bound to the edge to delete.
        variable: Str,
    },
}

impl PlanOp {
    /// True if this operator mutates the graph (insert, set, remove or delete); nested sub-plans are
    /// not inspected.
    #[must_use]
    pub fn is_dml(&self) -> bool {
        matches!(
            self,
            Self::InsertVertex { .. }
                | Self::InsertEdge { .. }
                | Self::SetProperties { .. }
                | Self::RemoveProperties { .. }
                | Self::DeleteVertex { .. }
                | Self::DetachDeleteVertex { .. }
                | Self::DeleteEdge { .. }
        )
    }
}

fn ops_are_pure_insert(ops: &[PlanOp]) -> bool {
    let mut has_insert = false;
    for op in ops {
        match op {
            PlanOp::InsertVertex { .. } | PlanOp::InsertEdge { .. } => has_insert = true,
            // Pure-output boundaries are safe: they neither read graph state nor mutate it.
            PlanOp::Project { .. } | PlanOp::Materialize { .. } => {}
            // Any scan/index/expand/match, non-insert DML, or other operator reads or binds
            // existing state (or is not classifiable as new-only), so the plan is not pure-insert.
            _ => return false,
        }
    }
    has_insert
}

/// True for the leading-anchor operators a router can resolve to a shard set by index lookup: a
/// labeled vertex scan or an indexed (vertex/edge) scan / index intersection. An unlabeled full
/// `NodeScan` and a `ConditionalIndexScan` (which may fall back to a full scan) are excluded —
/// neither pins the read to a bounded, index-resolvable anchor.
fn op_is_seedable_anchor(op: &PlanOp) -> bool {
    matches!(
        op,
        PlanOp::NodeScan { label: Some(_), .. }
            | PlanOp::IndexScan { .. }
            | PlanOp::EdgeIndexScan { .. }
            | PlanOp::IndexIntersection { .. }
    )
}

/// True for any operator that reads or binds existing graph state. The complement (returned
/// false) is the set of *row-local* operators that consume rows produced upstream — pure
/// row-shaping (filter/project/sort/limit/aggregate/let/for/materialize/topk) and DML mutations on
/// already-bound rows or brand-new elements. Any operator not on the row-local allowlist is
/// treated as an existing-state read, so a newly added [`PlanOp`] variant is conservatively
/// excluded from a single-anchor bundle until it is classified.
fn op_reads_existing_graph(op: &PlanOp) -> bool {
    !matches!(
        op,
        PlanOp::PropertyFilter { .. }
            | PlanOp::Filter { .. }
            | PlanOp::Let { .. }
            | PlanOp::For { .. }
            | PlanOp::Aggregate { .. }
            | PlanOp::Project { .. }
            | PlanOp::Sort { .. }
            | PlanOp::Limit { .. }
            | PlanOp::TopK { .. }
            | PlanOp::Materialize { .. }
            | PlanOp::InsertVertex { .. }
            | PlanOp::InsertEdge { .. }
            | PlanOp::SetProperties { .. }
            | PlanOp::RemoveProperties { .. }
            | PlanOp::DeleteVertex { .. }
            | PlanOp::DetachDeleteVertex { .. }
            | PlanOp::DeleteEdge { .. }
    )
}

fn ops_contain_dml(ops: &[PlanOp]) -> bool {
    ops.iter().any(|op| {
        if op.is_dml() {
            return true;
        }
        match op {
            PlanOp::HashJoin { left, right, .. } => ops_contain_dml(left) || ops_contain_dml(right),
            PlanOp::CartesianProduct { left, right } => {
                ops_contain_dml(left) || ops_contain_dml(right)
            }
            PlanOp::SetOperation { right, .. } => ops_contain_dml(&right.ops),
            PlanOp::OptionalMatch { sub_plan } => ops_contain_dml(sub_plan),
            PlanOp::SemiApply { sub_plan, .. } => ops_contain_dml(sub_plan),
            PlanOp::InlineProcedureCall { sub_plan, .. } => ops_contain_dml(&sub_plan.ops),
            PlanOp::UseGraph {
                sub_plan: Some(sp), ..
            } => ops_contain_dml(sp),
            _ => false,
        }
    })
}

fn collect_label_uses_in_expr(expr: &Expr, uses: &mut PlanLabelUses) {
    if let ExprKind::IsLabeled { label, .. } = &expr.kind {
        collect_label_uses_in_label_expr(label, uses);
    }
    crate::expr_children::for_each_immediate_child_expr(expr, |child| {
        collect_label_uses_in_expr(child, uses);
    });
}

fn collect_label_uses_in_label_expr(expr: &LabelExpr, uses: &mut PlanLabelUses) {
    match expr {
        LabelExpr::Name(name) => {
            let label_ref = NodeLabelRef::new(name.as_str());
            uses.add_node(&label_ref, LabelUseIntent::ReadExisting);
        }
        LabelExpr::And(left, right) | LabelExpr::Or(left, right) => {
            collect_label_uses_in_label_expr(left, uses);
            collect_label_uses_in_label_expr(right, uses);
        }
        LabelExpr::Not(inner) => collect_label_uses_in_label_expr(inner, uses),
        LabelExpr::Wildcard => {}
    }
}
fn collect_label_uses_in_ops(ops: &[PlanOp], uses: &mut PlanLabelUses) {
    for op in ops {
        match op {
            PlanOp::KeepBindings { .. } => {}
            PlanOp::NodeScan { label, .. } => {
                if let Some(label) = label {
                    uses.add_node(label, LabelUseIntent::ReadExisting);
                }
            }
            PlanOp::TextScan { label, .. } => {
                uses.add_node(label, LabelUseIntent::ReadExisting);
            }
            PlanOp::EdgeBindEndpoints { label, .. } | PlanOp::Expand { label, .. } => {
                if let Some(label) = label {
                    uses.add_edge(label, LabelUseIntent::ReadExisting);
                }
            }
            PlanOp::ShortestPath { label, .. } => {
                if let Some(label) = label {
                    uses.add_edge(label, LabelUseIntent::ReadExisting);
                }
                for_each_row_expr(op, |expr| collect_label_uses_in_expr(expr, uses));
            }
            PlanOp::ExpandFilter {
                label, dst_filter, ..
            } => {
                if let Some(label) = label {
                    uses.add_edge(label, LabelUseIntent::ReadExisting);
                }
                for pred in dst_filter {
                    collect_label_uses_in_expr(pred, uses);
                }
            }
            PlanOp::ConditionalIndexScan { fallback_label, .. } => {
                if let Some(label) = fallback_label {
                    uses.add_node(label, LabelUseIntent::ReadExisting);
                }
            }
            PlanOp::InsertVertex { labels, .. } => {
                for label in labels {
                    uses.add_node(label, LabelUseIntent::CreateIfMissing);
                }
            }
            PlanOp::InsertEdge { labels, .. } => {
                for label in labels {
                    uses.add_edge(label, LabelUseIntent::CreateIfMissing);
                }
            }
            PlanOp::SetProperties { items } => {
                for item in items {
                    if let SetPlanItem::Label { label, .. } = item {
                        uses.add_node(label, LabelUseIntent::CreateIfMissing);
                    }
                }
            }
            PlanOp::RemoveProperties { items } => {
                for item in items {
                    if let RemovePlanItem::Label { label, .. } = item {
                        uses.add_node(label, LabelUseIntent::ReadExisting);
                    }
                }
            }
            PlanOp::WorstCaseOptimalJoin { edges, .. } => {
                for edge in edges {
                    if let Some(label) = &edge.label {
                        uses.add_edge(label, LabelUseIntent::ReadExisting);
                    }
                }
            }
            PlanOp::HashJoin { left, right, .. } => {
                collect_label_uses_in_ops(left, uses);
                collect_label_uses_in_ops(right, uses);
            }
            PlanOp::CartesianProduct { left, right } => {
                collect_label_uses_in_ops(left, uses);
                collect_label_uses_in_ops(right, uses);
            }
            PlanOp::SetOperation { right, .. } => {
                collect_label_uses_in_ops(&right.ops, uses);
            }
            PlanOp::OptionalMatch { sub_plan } => collect_label_uses_in_ops(sub_plan, uses),
            PlanOp::SemiApply { hops, sub_plan, .. } => {
                // The declarative chain is the shape contract; the executable lowering
                // repeats it (single construction site). Both register identically.
                for hop in hops {
                    uses.add_edge(&hop.edge_label, LabelUseIntent::ReadExisting);
                    uses.add_node(&hop.dst_label, LabelUseIntent::ReadExisting);
                }
                for_each_row_expr(op, |expr| collect_label_uses_in_expr(expr, uses));
                collect_label_uses_in_ops(sub_plan, uses);
            }
            PlanOp::InlineProcedureCall { sub_plan, .. } => {
                collect_label_uses_in_ops(&sub_plan.ops, uses);
            }
            PlanOp::UseGraph {
                sub_plan: Some(sub_plan),
                ..
            } => collect_label_uses_in_ops(sub_plan, uses),
            // A label test in a row expression (`WHERE n:L`, or the `IsLabeled` filter the
            // planner keeps beside a property-index anchor) reads that label's id from the
            // Router-resolved table like a scan does.
            PlanOp::PropertyFilter { .. }
            | PlanOp::Let { .. }
            | PlanOp::For { .. }
            | PlanOp::Filter { .. }
            | PlanOp::Search { .. }
            | PlanOp::Aggregate { .. }
            | PlanOp::Project { .. }
            | PlanOp::Sort { .. }
            | PlanOp::TopK { .. }
            | PlanOp::Materialize { .. } => {
                for_each_row_expr(op, |expr| collect_label_uses_in_expr(expr, uses));
            }
            PlanOp::IndexScan { .. }
            | PlanOp::EdgeIndexScan { .. }
            | PlanOp::CallProcedure { .. }
            | PlanOp::UseGraph { sub_plan: None, .. }
            | PlanOp::Limit { .. }
            | PlanOp::IndexIntersection { .. }
            | PlanOp::DeleteVertex { .. }
            | PlanOp::DetachDeleteVertex { .. }
            | PlanOp::DeleteEdge { .. } => {}
        }
    }
}

fn collect_property_names_from_expr(expr: &Expr, uses: &mut PlanPropertyUses) {
    match &expr.kind {
        ExprKind::RecordLiteral(fields) | ExprKind::RecordConstructor(fields) => {
            for (name, _) in fields {
                let name: Str = name.as_str().into();
                uses.add_property(&name, PropertyUseIntent::CreateIfMissing);
            }
        }
        _ => {}
    }
}

fn collect_read_properties_from_expr(expr: &Expr, uses: &mut PlanPropertyUses) {
    // Only the property whose immediate base is a graph variable is a graph property.
    // Nested suffixes such as e.stats.score refer to fields of a returned record and
    // must not be interned as graph properties.
    if let ExprKind::PropertyAccess {
        expr: base,
        property,
    } = &expr.kind
        && matches!(base.kind, ExprKind::Variable(_))
    {
        uses.add_property(
            &Str::from(property.as_str()),
            PropertyUseIntent::ReadExisting,
        );
    }
    crate::expr_children::for_each_immediate_child_expr(expr, |child| {
        collect_read_properties_from_expr(child, uses);
    });
}

fn add_property_projection(uses: &mut PlanPropertyUses, projection: Option<&[Str]>) {
    if let Some(properties) = projection {
        for name in properties {
            uses.add_property(name, PropertyUseIntent::ReadExisting);
        }
    }
}

fn collect_property_uses_in_ops(ops: &[PlanOp], uses: &mut PlanPropertyUses) {
    for op in ops {
        match op {
            PlanOp::NodeScan {
                property_projection,
                ..
            } => add_property_projection(uses, property_projection.as_deref()),
            PlanOp::IndexScan {
                property,
                property_projection,
                ..
            } => {
                uses.add_property(property, PropertyUseIntent::ReadExisting);
                add_property_projection(uses, property_projection.as_deref());
            }
            PlanOp::EdgeIndexScan {
                property,
                property_projection,
                ..
            } => {
                uses.add_property(property, PropertyUseIntent::ReadExisting);
                add_property_projection(uses, property_projection.as_deref());
            }
            PlanOp::ConditionalIndexScan {
                candidates,
                property_projection,
                ..
            } => {
                for candidate in candidates {
                    uses.add_property(&candidate.property, PropertyUseIntent::ReadExisting);
                }
                add_property_projection(uses, property_projection.as_deref());
            }
            PlanOp::IndexIntersection {
                scans,
                property_projection,
                ..
            } => {
                for spec in scans {
                    uses.add_property(&spec.property, PropertyUseIntent::ReadExisting);
                }
                add_property_projection(uses, property_projection.as_deref());
            }
            PlanOp::Expand {
                indexed_edge_equality,
                edge_property_projection,
                dst_property_projection,
                ..
            }
            | PlanOp::ExpandFilter {
                indexed_edge_equality,
                edge_property_projection,
                dst_property_projection,
                ..
            } => {
                if let Some((property, _)) = indexed_edge_equality {
                    uses.add_property(property, PropertyUseIntent::ReadExisting);
                }
                add_property_projection(uses, edge_property_projection.as_deref());
                add_property_projection(uses, dst_property_projection.as_deref());
            }
            PlanOp::EdgeBindEndpoints {
                near_property_projection,
                far_property_projection,
                ..
            } => {
                add_property_projection(uses, near_property_projection.as_deref());
                add_property_projection(uses, far_property_projection.as_deref());
            }
            PlanOp::InsertVertex { properties, .. } | PlanOp::InsertEdge { properties, .. } => {
                for assignment in properties {
                    uses.add_property(&assignment.name, PropertyUseIntent::CreateIfMissing);
                }
            }
            PlanOp::SetProperties { items } => {
                for item in items {
                    match item {
                        SetPlanItem::Property { property, .. } => {
                            let top = Str::from(property.split('.').next().unwrap_or(property));
                            uses.add_property(&top, PropertyUseIntent::CreateIfMissing);
                        }
                        SetPlanItem::AllProperties { value, .. } => {
                            collect_property_names_from_expr(value, uses);
                        }
                        SetPlanItem::Label { .. } => {}
                    }
                }
            }
            PlanOp::RemoveProperties { items } => {
                for item in items {
                    if let RemovePlanItem::Property { property, .. } = item {
                        let top = Str::from(property.split('.').next().unwrap_or(property));
                        uses.add_property(&top, PropertyUseIntent::ReadExisting);
                    }
                }
            }
            PlanOp::HashJoin { left, right, .. } => {
                collect_property_uses_in_ops(left, uses);
                collect_property_uses_in_ops(right, uses);
            }
            PlanOp::CartesianProduct { left, right } => {
                collect_property_uses_in_ops(left, uses);
                collect_property_uses_in_ops(right, uses);
            }
            PlanOp::SetOperation { right, .. } => {
                collect_property_uses_in_ops(&right.ops, uses);
            }
            PlanOp::OptionalMatch { sub_plan } => collect_property_uses_in_ops(sub_plan, uses),
            PlanOp::SemiApply { sub_plan, .. } => {
                for_each_row_expr(op, |expr| collect_read_properties_from_expr(expr, uses));
                collect_property_uses_in_ops(sub_plan, uses);
            }
            PlanOp::InlineProcedureCall { sub_plan, .. } => {
                collect_property_uses_in_ops(&sub_plan.ops, uses);
            }
            PlanOp::UseGraph {
                sub_plan: Some(sub_plan),
                ..
            } => collect_property_uses_in_ops(sub_plan, uses),
            PlanOp::WorstCaseOptimalJoin { edges, .. } => {
                for edge in edges {
                    if let Some((property, _)) = &edge.indexed_edge_equality {
                        uses.add_property(property, PropertyUseIntent::ReadExisting);
                    }
                }
            }
            _ => for_each_row_expr(op, |expr| collect_read_properties_from_expr(expr, uses)),
        }
    }
}

/// Visits every row expression an operator evaluates: filter predicates, the SEARCH provider's
/// arguments, projected columns, sort keys, aggregates, `LET`/`FOR` values, a shortest-path cost
/// and a semi-apply's terminal predicates. Scan and expand fields, nested plans and DML items are
/// not row expressions; the collectors walk those themselves.
fn for_each_row_expr(op: &PlanOp, mut visit: impl FnMut(&Expr)) {
    match op {
        PlanOp::PropertyFilter {
            predicates: exprs, ..
        }
        | PlanOp::SemiApply {
            terminal_predicates: exprs,
            ..
        } => {
            for expr in exprs {
                visit(expr);
            }
        }
        PlanOp::Filter { condition, .. } => visit(condition),
        PlanOp::Search { provider, .. } => {
            for operand in provider.operands() {
                visit(operand);
            }
            if let Some(filter) = provider.filter() {
                visit(filter);
            }
        }
        // Plan 0068: row-local operators can reference graph properties in their
        // column/order/aggregate/let/for expressions. Previously these were only
        // collected via property_projection on scan/expand operators, so the Router-
        // resolved property table for SEARCH subplans omitted RETURN-clause properties
        // such as `body` (the Plan 0067/0068 regression test
        // `alice_semantic_feed_body_regression` covered this; its social-demo gateway
        // PocketIC target was removed 2026-08-03 pending an independent target).
        PlanOp::Project { columns, .. } | PlanOp::Materialize { columns, .. } => {
            for column in columns {
                visit(&column.expr);
            }
        }
        PlanOp::Sort { order_by } | PlanOp::TopK { order_by, .. } => {
            for item in &order_by.items {
                visit(&item.expr);
            }
        }
        PlanOp::Aggregate {
            group_by,
            aggregates,
        } => {
            for expr in group_by {
                visit(expr);
            }
            for spec in aggregates {
                for expr in [&spec.expr, &spec.expr2, &spec.filter]
                    .into_iter()
                    .flatten()
                {
                    visit(expr);
                }
                for item in spec.order_by.iter().flat_map(|order_by| &order_by.items) {
                    visit(&item.expr);
                }
            }
        }
        PlanOp::For { list, .. } => visit(list),
        PlanOp::Let { bindings } => {
            for binding in bindings {
                visit(&binding.value);
            }
        }
        PlanOp::ShortestPath {
            cost: ShortestPathCost::EdgeCostExpr { expr, .. },
            ..
        } => visit(expr),
        _ => {}
    }
}

// ════════════════════════════════════════════════════════════════════════════════
// Supporting types
// ════════════════════════════════════════════════════════════════════════════════

/// A property assignment for INSERT/SET operations.
#[derive(Clone, Debug)]
pub struct PropertyAssignment {
    /// Property name.
    pub name: Str,
    /// Expression giving the value.
    pub value: Expr,
}

/// A single SET plan item.
#[derive(Clone, Debug)]
pub enum SetPlanItem {
    /// SET v.property = value
    Property {
        /// Bound variable whose property is set.
        variable: Str,
        /// Property name; may be a dotted path whose first part is the top-level property.
        property: Str,
        /// Expression giving the new value.
        value: Expr,
    },
    /// SET v = expr (replace all properties)
    AllProperties {
        /// Bound variable whose properties are replaced.
        variable: Str,
        /// Record expression giving the new properties.
        value: Expr,
    },
    /// SET v IS Label
    Label {
        /// Bound vertex variable.
        variable: Str,
        /// Label added to the vertex.
        label: NodeLabelRef,
    },
}

/// A single REMOVE plan item.
#[derive(Clone, Debug)]
pub enum RemovePlanItem {
    /// REMOVE v.property
    Property {
        /// Bound variable.
        variable: Str,
        /// Property removed.
        property: Str,
    },
    /// REMOVE v IS Label
    Label {
        /// Bound vertex variable.
        variable: Str,
        /// Label removed from the vertex.
        label: NodeLabelRef,
    },
}

/// A value used in index scan predicates.
#[derive(Clone, Debug, PartialEq)]
pub enum ScanValue {
    /// A literal constant.
    Literal(gleaph_gql::Value),
    /// A query parameter reference.
    Parameter(Str),
    /// Union of point probes: matches rows whose indexed property equals any
    /// element (vertex `WHERE v.prop IN (…)` anchor). Elements are resolved
    /// independently; a missing parameter or unencodable element fails the
    /// scan fail-closed instead of silently narrowing the union.
    InList(Vec<ScanValue>),
    /// Text prefix probe: matches rows whose indexed TEXT property starts with
    /// the bound pattern (`WHERE v.prop STARTS WITH <literal | $param>`
    /// anchor). The executor lowers the resolved pattern into one half-open
    /// encoded interval via `text_prefix_range_bounds`; a missing parameter
    /// fails closed, a Null pattern matches no row under three-valued logic,
    /// and a non-TEXT resolved pattern falls back to the non-index scan path.
    TextPrefix(Box<ScanValue>),
}

// CmpOp is re-exported from gleaph_gql::ast::CmpOp.

/// A comparison that can be evaluated directly against fixed-width edge inline property bytes.
#[derive(Clone, Debug, PartialEq)]
pub struct EdgeInlinePropertyPredicate {
    /// Comparison with the stored property on the left.
    pub op: CmpOp,
    /// The value compared with.
    pub value: ScanValue,
}

/// Vector metric evaluated directly against fixed-width `VectorF32` edge inline property bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EdgeVectorMetric {
    /// Dot product; larger is more similar.
    Dot,
    /// Squared Euclidean distance; smaller is more similar.
    L2Squared,
    /// Cosine distance (1 - cosine similarity); smaller is more similar.
    CosineDistance,
}

/// A vector score comparison that can be evaluated directly against edge inline property bytes.
#[derive(Clone, Debug, PartialEq)]
pub struct EdgeInlineVectorPredicate {
    /// How the stored vector is scored against `query`.
    pub metric: EdgeVectorMetric,
    /// The query vector.
    pub query: ScanValue,
    /// Comparison with the score on the left.
    pub op: CmpOp,
    /// The score threshold compared with.
    pub threshold: ScanValue,
}

/// Search provider in a physical plan. Provider-neutral: no Router / vector-canister
/// semantics are resolved here.
#[derive(Clone, Debug, PartialEq)]
pub enum SearchProviderPlan {
    /// Search a named vector index (`VECTOR INDEX name FOR query [WHERE filter] LIMIT limit`).
    VectorIndex {
        /// Qualified index name, one part per dotted segment.
        index_name: Vec<Str>,
        /// Expression giving the query vector.
        query: Expr,
        /// The full-text index ranked alongside the vector index in a hybrid search.
        text: Option<Box<TextRetrieverPlan>>,
        /// Expression giving the maximum number of hits.
        limit: Expr,
        /// Optional `WHERE` predicate restricting the hits.
        filter: Option<Expr>,
    },
}

/// `TEXT INDEX name FOR query` of a hybrid search: the Router fuses its ranking with the
/// vector index's.
#[derive(Clone, Debug, PartialEq)]
pub struct TextRetrieverPlan {
    /// Qualified text index name, one part per dotted segment.
    pub index_name: Vec<Str>,
    /// Expression giving the text query.
    pub query: Expr,
    /// `WEIGHT` of the vector index's ranking; absent is 1.
    pub vector_weight: Option<Expr>,
    /// `WEIGHT` of this index's ranking; absent is 1.
    pub text_weight: Option<Expr>,
}

impl SearchProviderPlan {
    /// Expression giving the query vector.
    #[must_use]
    pub fn query(&self) -> &Expr {
        match self {
            Self::VectorIndex { query, .. } => query,
        }
    }

    /// Expression giving the maximum number of hits.
    #[must_use]
    pub fn limit(&self) -> &Expr {
        match self {
            Self::VectorIndex { limit, .. } => limit,
        }
    }

    /// The provider's `WHERE` predicate, if written.
    #[must_use]
    pub fn filter(&self) -> Option<&Expr> {
        match self {
            Self::VectorIndex { filter, .. } => filter.as_ref(),
        }
    }

    /// The full-text index of a hybrid search.
    #[must_use]
    pub fn text(&self) -> Option<&TextRetrieverPlan> {
        match self {
            Self::VectorIndex { text, .. } => text.as_deref(),
        }
    }

    /// Every operand evaluated once per search rather than per row: the vector query, the text
    /// query and the weights of a hybrid search, and the limit. The filter is not one of them.
    pub fn operands(&self) -> impl Iterator<Item = &Expr> {
        let text = self.text();
        [
            Some(self.query()),
            text.map(|text| &text.query),
            text.and_then(|text| text.vector_weight.as_ref()),
            text.and_then(|text| text.text_weight.as_ref()),
            Some(self.limit()),
        ]
        .into_iter()
        .flatten()
    }
}

/// Output alias for a `PlanOp::Search`.
#[derive(Clone, Debug, PartialEq)]
pub struct SearchOutputPlan {
    /// Whether the alias holds a score or a distance.
    pub kind: SearchOutputKind,
    /// Variable bound to the score or distance on each row.
    pub alias: Str,
}

/// Whether a search output alias represents a score or a distance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchOutputKind {
    /// `SCORE AS alias`: larger means a better match.
    Score,
    /// `DISTANCE AS alias`: smaller means a better match.
    Distance,
}

/// Variable-length expansion bounds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VarLenSpec {
    /// Minimum number of hops.
    pub min: u64,
    /// Maximum number of hops; `None` for no upper bound.
    pub max: Option<u64>,
}

/// Cost model for shortest-path search.
#[derive(Clone, Debug, PartialEq)]
pub enum ShortestPathCost {
    /// Unweighted hop count (breadth-first).
    HopCount,
    /// Per-hop edge cost from an extension expression; total path cost is the sum.
    EdgeCostExpr {
        /// Variable that `expr` uses to refer to each hop's edge.
        edge_var: Str,
        /// Per-edge cost expression.
        expr: Expr,
    },
}

/// Shortest-path mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShortestMode {
    /// Any single shortest path.
    AnyShortest,
    /// All shortest paths.
    AllShortest,
    /// Up to k shortest paths (one output row per path).
    ShortestK(u64),
    /// Up to k shortest paths grouped into one row (`SHORTEST k GROUP`).
    ShortestKGroup(u64),
}

impl ShortestMode {
    /// Hop-count / weighted k-shortest limit shared by [`ShortestK`] and [`ShortestKGroup`].
    #[must_use]
    pub fn shortest_k_limit(self) -> Option<u64> {
        match self {
            Self::ShortestK(k) | Self::ShortestKGroup(k) => Some(k),
            _ => None,
        }
    }

    /// When true, path and edge bindings are emitted as groups on a single row.
    #[must_use]
    pub fn emits_path_group(self) -> bool {
        matches!(self, Self::ShortestKGroup(_))
    }
}

/// A candidate for conditional index scan.
#[derive(Clone, Debug)]
pub struct ConditionalScanCandidate {
    /// Parameter name to check for null.
    pub param_name: Str,
    /// Property to scan on.
    pub property: Str,
    /// Variable to bind.
    pub variable: Str,
    /// Comparison operator.
    pub cmp: CmpOp,
}

/// An aggregate specification within an Aggregate op.
#[derive(Clone, Debug, PartialEq)]
pub struct AggregateSpec {
    /// Aggregate function (typed; mirrors [`gleaph_gql::ast::ExprKind::Aggregate`]).
    pub func: AggregateFunc,
    /// Primary aggregated expression (`None` for `COUNT(*)` / [`AggregateFunc::CountStar`]).
    pub expr: Option<Expr>,
    /// Second argument (e.g. percentile fraction for `PERCENTILE_CONT` / `PERCENTILE_DISC`).
    pub expr2: Option<Expr>,
    /// Whether `DISTINCT` is applied.
    pub distinct: bool,
    /// Optional `FILTER (WHERE ...)` predicate.
    pub filter: Option<Expr>,
    /// Optional aggregate-local `ORDER BY` (e.g. `COLLECT_LIST` ordering).
    pub order_by: Option<OrderByClause>,
    /// Output alias.
    pub alias: Option<Str>,
}

/// A column in a Project op.
#[derive(Clone, Debug)]
pub struct ProjectColumn {
    /// Expression giving the column value.
    pub expr: Expr,
    /// Column name from `AS`; `None` derives the name from the expression.
    pub alias: Option<Str>,
}

// ════════════════════════════════════════════════════════════════════════════════
// PlanAnnotations
// ════════════════════════════════════════════════════════════════════════════════

/// Metadata and annotations produced during planning.
#[derive(Clone, Debug, Default)]
pub struct PlanAnnotations {
    /// Semantic analysis metadata surfaced for explain/debugging.
    pub semantic: SemanticPlanAnnotations,
    /// Optimizer and planning metadata used for costing and execution hints.
    pub optimizer: OptimizerPlanAnnotations,
}

/// Semantic analysis metadata produced during planning.
#[derive(Clone, Debug, Default)]
pub struct SemanticPlanAnnotations {
    /// All property accesses detected in the query (e.g. "n.name", "e.weight").
    pub property_accesses: Option<Vec<Str>>,
    /// Property accesses in WHERE clauses only.
    pub where_property_accesses: Option<Vec<Str>>,
    /// WHERE properties that have indexes available.
    pub indexable_properties: Option<Vec<Str>>,
    /// Whether the query uses aggregate functions.
    pub has_aggregate: bool,
    /// Flow-sensitive narrowing facts.
    pub narrowing_facts: Option<Vec<crate::semantic::NarrowingFact>>,
}

/// Optimizer and planning metadata produced during planning.
#[derive(Clone, Debug, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "ratchet: fold the dependent flags into an enum"
)]
pub struct OptimizerPlanAnnotations {
    /// The variable chosen as the scan anchor (starting point).
    pub anchor: Option<AnchorInfo>,
    /// Pending full-text relevance seed for one variable: a WHERE
    /// `text_score(…)` threshold conjunct was drained from the residual set and the
    /// named variable's seed scan must become a [`PlanOp::TextScan`].
    pub text_seed: Option<TextSeedInfo>,
    /// Estimated result row count.
    pub estimated_rows: Option<f64>,
    /// Estimated total cost (arbitrary unit).
    pub estimated_cost: Option<f64>,
    /// Whether limit pushdown was applied.
    pub limit_pushdown_applied: bool,
    /// Filter pushdown stages (which predicates were pushed to which stage).
    pub filter_pushdown_stages: Vec<usize>,
    /// Whether the plan is statically contradictory (unsatisfiable pattern).
    pub statically_contradictory: bool,
    /// Recommended hop execution order (indices into the hops array).
    pub join_order: Option<Vec<usize>>,
    /// Whether `EVFusion` (Expand-Vertex filter fusion) was applied.
    pub ev_fusion_applied: bool,
    /// Whether `TopK` fusion (Sort+Limit → `TopK`) was applied.
    pub topk_applied: bool,
    /// Whether predicate reordering by selectivity was applied.
    pub predicate_reordering_applied: bool,
    /// Common subexpressions detected across the plan (annotation-only).
    pub common_subexpressions: Option<Vec<Str>>,
    /// Suggested row count after which executor should re-evaluate the plan.
    pub reoptimize_after_rows: Option<u64>,
    /// Op indices where executor should verify cardinality matches estimates.
    pub cardinality_check_points: Vec<usize>,
    /// Whether late projection optimization was applied.
    pub late_project_applied: bool,
    /// Detected cyclic patterns (e.g., triangles) for potential WCOJ.
    pub cyclic_patterns: Option<Vec<CyclicPattern>>,
    /// Remote `USE GRAPH` pushdown capability analysis per encountered focused graph.
    pub use_graph_pushdown: Vec<UseGraphPushdownInfo>,
}

/// A detected cyclic pattern in a graph query (e.g., triangle).
#[derive(Clone, Debug)]
pub struct CyclicPattern {
    /// Variables forming the cycle.
    pub variables: Vec<Str>,
}

/// Planner-side summary of whether one `USE GRAPH` sub-plan can be translated for remote pushdown.
#[derive(Clone, Debug)]
pub struct UseGraphPushdownInfo {
    /// Name of the focused graph.
    pub graph_name: String,
    /// True when the sub-plan can be sent to the remote graph.
    pub supported: bool,
    /// Why the sub-plan cannot be pushed down; `None` when `supported`.
    pub reason: Option<String>,
}

/// A column yielded from a procedure call.
#[derive(Clone, Debug)]
pub struct YieldColumn {
    /// Column name the procedure yields.
    pub name: Str,
    /// Variable the column is bound to (`AS`); `None` keeps `name`.
    pub alias: Option<Str>,
}

/// A single index scan specification for index intersection.
#[derive(Clone, Debug)]
pub struct IndexScanSpec {
    /// The indexed vertex property.
    pub property: Str,
    /// The probe value.
    pub value: ScanValue,
    /// Always `Eq` from the planner (intersections are built from equality conjuncts only); the
    /// graph executor rejects any other comparison.
    pub cmp: CmpOp,
}

/// Ranking contract of a `text_score` `TopK` barrier: score direction plus null
/// placement. Only three of the six `ORDER BY` spellings lower — an explicit
/// `DESC NULLS FIRST` never fuses and fails closed at validation, while a bare
/// `DESC` lowers with the nulls-last barrier contract (a deliberate deviation
/// from the GQL DESC default, documented at the barrier).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextTopkRank {
    /// `ORDER BY score DESC [NULLS LAST]` (bare `DESC` included): the `limit`
    /// highest-scoring rows, nulls trailing.
    ScoreDescNullsLast,
    /// `ORDER BY score ASC [NULLS LAST]` (bare `ASC` included): the `limit`
    /// lowest-scoring rows, nulls trailing (GQL-conformant, no deviation).
    ScoreAscNullsLast,
    /// `ORDER BY score ASC NULLS FIRST`: nulls heading, then the `limit`
    /// lowest-scoring rows — the missing-data sweep shape.
    ScoreAscNullsFirst,
}

/// How a [`PlanOp::TextScan`] matches documents to its query text. Each kind is named by
/// the scoring function a query writes, so a scan and a residual call agree on the kind
/// exactly when they agree on the function.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextMatch {
    /// `text_score`: documents holding any of the query's terms.
    Terms,
    /// `text_phrase_score`: documents holding the query's words in order, next to each
    /// other. Needs a TEXT index created `WITH POSITIONS`.
    Phrase,
}

impl TextMatch {
    const ALL: [Self; 2] = [Self::Terms, Self::Phrase];

    /// The scoring function that asks for this kind of match.
    #[must_use]
    pub fn function_name(self) -> &'static str {
        match self {
            Self::Terms => "text_score",
            Self::Phrase => "text_phrase_score",
        }
    }

    /// The kind a scoring function call asks for: `name` is one unqualified part naming a
    /// scoring function, compared case-insensitively. `None` for any other function.
    #[must_use]
    pub fn of_function(name: &gleaph_gql::ast::ObjectName) -> Option<Self> {
        let [part] = name.parts.as_slice() else {
            return None;
        };
        Self::ALL
            .into_iter()
            .find(|kind| part.eq_ignore_ascii_case(kind.function_name()))
    }
}

/// The query of a [`PlanOp::TextScan`]: its text and how documents match it. Two scoring
/// calls name the same scan only when both parts agree.
#[derive(Clone, Debug, PartialEq)]
pub struct TextQuery {
    text: ScanValue,
    matching: TextMatch,
}

impl TextQuery {
    /// A query whose `text` is a Text literal or a parameter.
    #[must_use]
    pub fn new(text: ScanValue, matching: TextMatch) -> Self {
        Self { text, matching }
    }

    /// The query text: a Text literal or a parameter.
    #[must_use]
    pub fn text(&self) -> &ScanValue {
        &self.text
    }

    /// How documents match the text.
    #[must_use]
    pub fn matching(&self) -> TextMatch {
        self.matching
    }
}

/// Delivery mode of [`PlanOp::TextScan`].
#[derive(Clone, Debug)]
pub enum TextScanMode {
    /// Threshold mode (the decided contract's `WHERE text_score(…) > t` shape): keep
    /// vertices whose relevance score satisfies `cmp bound`. `Ge` is accepted alongside
    /// `Gt`; any other operator never lowers and fails closed at plan validation.
    Threshold {
        /// `Gt` or `Ge`.
        cmp: CmpOp,
        /// Score threshold: a literal or a parameter.
        bound: ScanValue,
    },
    /// Top-k mode (the decided contract's `ORDER BY text_score(…) DESC LIMIT k` shape,
    /// plus the `ASC` shapes): deliver only the `limit` rows under the `rank`
    /// contract. `limit` is an Int64 literal or a parameter resolved by the executor.
    TopK {
        /// Number of rows delivered.
        limit: ScanValue,
        /// Score direction and null placement.
        rank: TextTopkRank,
    },
    /// Compound mode (plan 0329): the fused `WHERE text_score(v.prop, Q) cmp t` +
    /// `ORDER BY text_score(v.prop, Q) DESC LIMIT k` shape (plus the `ASC` shapes).
    /// Keep only the vertices whose relevance score satisfies `cmp bound` (literal or
    /// parameter), then deliver the `limit` survivors under the `rank` contract with
    /// the deterministic key-ascending tie-break. `limit` is an Int64 literal
    /// (parity with the `TopK` lowering); the bound may be a literal or a parameter
    /// (parity with `Threshold`).
    ThresholdTopK {
        /// `Gt` or `Ge`.
        cmp: CmpOp,
        /// Score threshold: a literal or a parameter.
        bound: ScanValue,
        /// Number of rows delivered after the threshold.
        limit: ScanValue,
        /// Score direction and null placement.
        rank: TextTopkRank,
    },
}

/// An edge in a WCOJ plan: directed hop from pattern `src` to `dst` (cycle closes on last→first).
#[derive(Clone, Debug)]
pub struct WcojEdge {
    /// Vertex variable the hop starts from.
    pub src: Str,
    /// Vertex variable the hop reaches.
    pub dst: Str,
    /// Variable bound to the traversed edge.
    pub variable: Str,
    /// Single edge label to follow; `None` for any label or when `label_expr` is set.
    pub label: Option<EdgeLabelRef>,
    /// General edge label predicate; when set, `label` is `None`.
    pub label_expr: Option<LabelExpr>,
    /// Direction of the [`PlanOp::Expand`] this hop came from, read from `src` to `dst` as written
    /// in the pattern; a cycle hop is taken only when its `Expand` already runs `src` to `dst`, so
    /// it is never flipped.
    pub direction: EdgeDirection,
    /// Variable-length segment (`None` = exactly one edge).
    pub var_len: Option<VarLenSpec>,
    /// Indexed edge equality (mutually exclusive with `var_len` in the planner).
    pub indexed_edge_equality: Option<(Str, ScanValue)>,
    /// Predicates on destination `dst` (from `ExpandFilter` / pattern fusion).
    pub dst_filter: Vec<Expr>,
    /// When set, executor binds hop auxiliary bytes under this name (same as [`PlanOp::Expand::hop_aux_binding`]).
    pub hop_aux_binding: Option<Str>,
}

/// One bounded traversal hop of [`PlanOp::SemiApply`] ([ADR 0082]): expand along
/// one concrete edge label in one direction to vertices of one concrete label.
#[derive(Clone, Debug)]
pub struct SemiHop {
    /// Edge label the hop traverses (wildcard labels are not grantable).
    pub edge_label: EdgeLabelRef,
    /// Direction the hop follows (ADR 0074 directedness rules apply at grant time).
    pub direction: EdgeDirection,
    /// Variable bound to the reached vertex inside [`PlanOp::SemiApply::sub_plan`].
    pub dst_variable: Str,
    /// Concrete destination label (unlabeled mid/dest vertices are not grantable).
    pub dst_label: NodeLabelRef,
}

/// A drained WHERE `text_score(…)` threshold conjunct awaiting its seed scan.
///
/// The conjunct is removed from the residual filter set at detection time — score
/// functions are not row-evaluable outside the scan that produced them — so
/// `emit_scan_for_node` must honor this seed or the plan loses the predicate entirely.
#[derive(Clone, Debug)]
pub struct TextSeedInfo {
    /// Variable whose seed scan becomes the [`PlanOp::TextScan`].
    pub variable: Str,
    /// Label of the variable; text coverage is declared per label and property.
    pub label: NodeLabelRef,
    /// The TEXT-indexed vertex property.
    pub property: Str,
    /// The query text and match kind.
    pub query: TextQuery,
    /// `Gt` or `Ge`.
    pub cmp: CmpOp,
    /// Score threshold: a literal or a parameter.
    pub bound: ScanValue,
}

/// Information about the chosen scan anchor.
#[derive(Clone, Debug)]
pub struct AnchorInfo {
    /// The variable name chosen as anchor.
    pub variable: Str,
    /// Why this anchor was chosen.
    pub source: AnchorSource,
}

/// The reason an anchor was chosen.
#[derive(Clone, Debug)]
pub enum AnchorSource {
    /// Equality predicate on an indexed property (best selectivity).
    PropertyEquality {
        /// The indexed property.
        property: Str,
    },
    /// Inline property from pattern: `(n:Label {prop: value})` or `(n WHERE n.prop = value)`.
    InlinePropertyEquality {
        /// The inline property.
        property: Str,
    },
    /// Range predicate on an indexed property.
    PropertyRange {
        /// The indexed property.
        property: Str,
        /// The range bound.
        value: ScanValue,
        /// Comparison with the property on the left.
        cmp: CmpOp,
    },
    /// Non-negated `STARTS WITH` prefix predicate on a range-indexed TEXT
    /// property. The pattern is a Text literal or a parameter; anything else
    /// never anchors and stays in the residual filter.
    PropertyPrefix {
        /// The range-indexed TEXT property.
        property: Str,
        /// The prefix: a Text literal or a parameter.
        pattern: ScanValue,
    },
    /// Lowest-cardinality label.
    LabelCardinality {
        /// The label with the fewest vertices.
        label: NodeLabelRef,
    },
    /// Schema-inferred endpoint.
    SchemaEndpoint,
    /// Full scan fallback.
    FullScan,
}

#[cfg(test)]
mod property_uses_tests {
    use super::*;
    use gleaph_gql::Value;
    use gleaph_gql::ast::{CmpOp, Expr, ExprKind, SortItem};
    use gleaph_gql::token::Span;

    #[test]
    fn property_filter_contributes_read_property_uses() {
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::NodeScan {
                variable: "n".into(),
                label: None,
                property_projection: None,
            },
            PlanOp::PropertyFilter {
                predicates: vec![Expr::new(ExprKind::Compare {
                    left: Box::new(Expr::new(ExprKind::PropertyAccess {
                        expr: Box::new(Expr::new(ExprKind::Variable("n".into()))),
                        property: "age".into(),
                    })),
                    op: CmpOp::Eq,
                    right: Box::new(Expr::new(ExprKind::Literal(Value::Int64(5)))),
                })],
                stage: 0,
            },
        ]);
        let uses = plan.property_uses();
        assert_eq!(
            uses.properties.get("age" as &str),
            Some(&PropertyUseIntent::ReadExisting)
        );
    }

    #[test]
    fn shortest_path_edge_cost_expr_contributes_read_property_uses() {
        use gleaph_gql::types::EdgeDirection;
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::NodeScan {
                variable: "a".into(),
                label: None,
                property_projection: None,
            },
            PlanOp::NodeScan {
                variable: "b".into(),
                label: None,
                property_projection: None,
            },
            PlanOp::ShortestPath {
                src: "a".into(),
                dst: "b".into(),
                edge: "e".into(),
                path_var: None,
                emit_edge_binding: true,
                emit_path_binding: false,
                mode: ShortestMode::AnyShortest,
                direction: EdgeDirection::PointingRight,
                label: Some("ROAD".into()),
                label_expr: None,
                var_len: Some(VarLenSpec {
                    min: 1,
                    max: Some(5),
                }),
                cost: ShortestPathCost::EdgeCostExpr {
                    edge_var: "e".into(),
                    expr: Expr::new(ExprKind::PropertyAccess {
                        expr: Box::new(Expr::new(ExprKind::Variable("e".into()))),
                        property: "distance".into(),
                    }),
                },
            },
        ]);
        let uses = plan.property_uses();
        assert_eq!(
            uses.properties.get("distance" as &str),
            Some(&PropertyUseIntent::ReadExisting),
            "COST BY e.distance must project 'distance' as a read property"
        );
    }

    #[test]
    fn nested_property_access_contributes_only_top_level_property_use() {
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::NodeScan {
                variable: "a".into(),
                label: None,
                property_projection: None,
            },
            PlanOp::Expand {
                src: "a".into(),
                edge: "e".into(),
                dst: "b".into(),
                direction: EdgeDirection::PointingRight,
                label: Some("AFFINITY".into()),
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
                emit_path_binding: false,
            },
            PlanOp::Filter {
                condition: Expr::new(ExprKind::Compare {
                    left: Box::new(Expr::new(ExprKind::PropertyAccess {
                        expr: Box::new(Expr::new(ExprKind::PropertyAccess {
                            expr: Box::new(Expr::new(ExprKind::Variable("e".into()))),
                            property: "stats".into(),
                        })),
                        property: "score".into(),
                    })),
                    op: CmpOp::Ge,
                    right: Box::new(Expr::new(ExprKind::Literal(Value::Float64(3.0)))),
                }),
            },
        ]);
        let uses = plan.property_uses();
        assert_eq!(
            uses.properties.get("stats" as &str),
            Some(&PropertyUseIntent::ReadExisting),
            "only the top-level graph property 'stats' should be a property use"
        );
        assert!(
            !uses.properties.contains_key("score" as &str),
            "record field 'score' must not be a graph property use"
        );
    }

    fn node_scan(var: &str) -> PlanOp {
        PlanOp::NodeScan {
            variable: var.into(),
            label: None,
            property_projection: None,
        }
    }

    fn prop(var: &str, property: &str) -> Expr {
        Expr::new(ExprKind::PropertyAccess {
            expr: Box::new(Expr::new(ExprKind::Variable(var.into()))),
            property: property.into(),
        })
    }

    fn sort_by(expr: Expr) -> OrderByClause {
        OrderByClause {
            span: Span { start: 0, end: 0 },
            items: vec![SortItem {
                span: Span { start: 0, end: 0 },
                expr,
                direction: None,
                null_order: None,
            }],
        }
    }

    #[test]
    fn project_column_property_use_contributes_read_existing() {
        let plan = PhysicalPlan::from_ops(vec![
            node_scan("p"),
            PlanOp::Project {
                columns: vec![ProjectColumn {
                    expr: prop("p", "body"),
                    alias: Some("body".into()),
                }],
                distinct: false,
            },
        ]);
        let uses = plan.property_uses();
        assert_eq!(
            uses.properties.get("body" as &str),
            Some(&PropertyUseIntent::ReadExisting),
            "Project column p.body must be collected as ReadExisting"
        );
    }

    #[test]
    fn materialize_column_property_use_contributes_read_existing() {
        let plan = PhysicalPlan::from_ops(vec![
            node_scan("p"),
            PlanOp::Materialize {
                columns: vec![ProjectColumn {
                    expr: prop("p", "body"),
                    alias: Some("body".into()),
                }],
                distinct: false,
            },
        ]);
        let uses = plan.property_uses();
        assert_eq!(
            uses.properties.get("body" as &str),
            Some(&PropertyUseIntent::ReadExisting),
            "Materialize column p.body must be collected as ReadExisting"
        );
    }

    #[test]
    fn sort_order_property_use_contributes_read_existing() {
        let plan = PhysicalPlan::from_ops(vec![
            node_scan("p"),
            PlanOp::Sort {
                order_by: sort_by(prop("p", "created_at")),
            },
        ]);
        let uses = plan.property_uses();
        assert_eq!(
            uses.properties.get("created_at" as &str),
            Some(&PropertyUseIntent::ReadExisting),
            "Sort expression p.created_at must be collected as ReadExisting"
        );
    }

    #[test]
    fn topk_order_property_use_contributes_read_existing() {
        let plan = PhysicalPlan::from_ops(vec![
            node_scan("p"),
            PlanOp::TopK {
                order_by: sort_by(prop("p", "created_at")),
                k: Expr::new(ExprKind::Literal(Value::Int64(5))),
                offset: None,
            },
        ]);
        let uses = plan.property_uses();
        assert_eq!(
            uses.properties.get("created_at" as &str),
            Some(&PropertyUseIntent::ReadExisting),
            "TopK ORDER BY expression must be collected as ReadExisting"
        );
    }

    #[test]
    fn aggregate_group_by_and_spec_property_uses_contribute_read_existing() {
        let plan = PhysicalPlan::from_ops(vec![
            node_scan("p"),
            PlanOp::Aggregate {
                group_by: vec![prop("p", "author")],
                aggregates: vec![AggregateSpec {
                    func: AggregateFunc::Sum,
                    expr: Some(prop("p", "score")),
                    expr2: None,
                    distinct: false,
                    filter: Some(Expr::new(ExprKind::Compare {
                        left: Box::new(prop("p", "is_public")),
                        op: CmpOp::Eq,
                        right: Box::new(Expr::new(ExprKind::Literal(Value::Bool(true)))),
                    })),
                    order_by: Some(sort_by(prop("p", "rank"))),
                    alias: Some("total".into()),
                }],
            },
        ]);
        let uses = plan.property_uses();
        for name in ["author", "score", "is_public", "rank"] {
            assert_eq!(
                uses.properties.get(name as &str),
                Some(&PropertyUseIntent::ReadExisting),
                "aggregate expression p.{name} must be collected"
            );
        }
    }

    #[test]
    fn for_list_property_use_contributes_read_existing() {
        let plan = PhysicalPlan::from_ops(vec![
            node_scan("p"),
            PlanOp::For {
                variable: "item".into(),
                list: prop("p", "tags"),
                ordinality: None,
                offset_keyword: false,
            },
        ]);
        let uses = plan.property_uses();
        assert_eq!(
            uses.properties.get("tags" as &str),
            Some(&PropertyUseIntent::ReadExisting),
            "FOR list expression p.tags must be collected as ReadExisting"
        );
    }

    #[test]
    fn let_binding_property_use_contributes_read_existing() {
        let plan = PhysicalPlan::from_ops(vec![
            node_scan("p"),
            PlanOp::Let {
                bindings: vec![LetBinding {
                    span: Span { start: 0, end: 0 },
                    variable: "b".into(),
                    value: prop("p", "body"),
                }],
            },
        ]);
        let uses = plan.property_uses();
        assert_eq!(
            uses.properties.get("body" as &str),
            Some(&PropertyUseIntent::ReadExisting),
            "LET binding value p.body must be collected as ReadExisting"
        );
    }
}
