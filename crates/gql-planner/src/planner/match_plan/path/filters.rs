use gleaph_gql::ast::*;

use super::super::result::flatten_conjunction;
use crate::anchor::{self, extract_simple_label};
use crate::plan::*;
use crate::stats::GraphStats;
use gleaph_graph_kernel::gql_dialect::{
    GLEAPH_VECTOR_COSINE_DISTANCE, GLEAPH_VECTOR_DOT, GLEAPH_VECTOR_L2_SQUARED,
};

/// Collect all inline predicates from a node pattern (properties + WHERE clause)
/// without emitting them as `PlanOps`. Used by `FilterIntoPattern` to fuse into `ExpandFilter`.
pub(super) fn collect_node_inline_predicates(var: &str, node: &NodePattern) -> Vec<Expr> {
    let mut preds = Vec::new();

    for p in &node.properties {
        preds.push(Expr::new(ExprKind::Compare {
            left: Box::new(Expr::new(ExprKind::PropertyAccess {
                expr: Box::new(Expr::new(ExprKind::Variable(var.to_string()))),
                property: p.name.clone(),
            })),
            op: CmpOp::Eq,
            right: Box::new(p.value.clone()),
        }));
    }

    if let Some(where_expr) = &node.where_clause {
        preds.extend(flatten_conjunction(where_expr));
    }

    preds
}

pub(super) fn quantifier_to_var_len(q: &PathQuantifier) -> Option<VarLenSpec> {
    match q {
        PathQuantifier::Star => Some(VarLenSpec { min: 0, max: None }),
        PathQuantifier::Plus => Some(VarLenSpec { min: 1, max: None }),
        PathQuantifier::Optional => Some(VarLenSpec {
            min: 0,
            max: Some(1),
        }),
        PathQuantifier::Fixed(n) => Some(VarLenSpec {
            min: *n,
            max: Some(*n),
        }),
        PathQuantifier::Range { lower, upper } => Some(VarLenSpec {
            min: *lower,
            max: *upper,
        }),
    }
}

pub(super) fn emit_bound_node_pattern_checks(
    var: &str,
    node: &NodePattern,
    require_non_null: bool,
    ops: &mut Vec<PlanOp>,
) {
    let mut predicates = Vec::new();
    if require_non_null {
        predicates.push(Expr::new(ExprKind::IsNotNull(Box::new(Expr::var(var)))));
    }
    if let Some(label) = &node.label {
        predicates.push(Expr::new(ExprKind::IsLabeled {
            expr: Box::new(Expr::var(var)),
            label: label.clone(),
            negated: false,
        }));
    }
    if !predicates.is_empty() {
        ops.push(PlanOp::PropertyFilter {
            predicates,
            stage: 0,
        });
    }
}

pub(super) fn emit_node_inline_filters(var: &str, node: &NodePattern, ops: &mut Vec<PlanOp>) {
    if !node.properties.is_empty() {
        let filter_exprs: Vec<Expr> = node
            .properties
            .iter()
            .map(|p| {
                Expr::new(ExprKind::Compare {
                    left: Box::new(Expr::new(ExprKind::PropertyAccess {
                        expr: Box::new(Expr::new(ExprKind::Variable(var.to_string()))),
                        property: p.name.clone(),
                    })),
                    op: CmpOp::Eq,
                    right: Box::new(p.value.clone()),
                })
            })
            .collect();
        ops.push(PlanOp::PropertyFilter {
            predicates: filter_exprs,
            stage: 0,
        });
    }

    if let Some(where_expr) = &node.where_clause {
        ops.push(PlanOp::PropertyFilter {
            predicates: flatten_conjunction(where_expr),
            stage: 0,
        });
    }
}

/// Planner-only: indexed edge equality plus residual edge filters.
#[derive(Default, Clone)]
pub(super) struct EdgeFilterFusion {
    pub(super) indexed_equality: Option<(Str, ScanValue)>,
    /// One-sided range bound fused into a leading `EdgeIndexScan`; the original predicate is
    /// retained as a residual filter so correctness never depends on pushdown succeeding.
    pub(super) indexed_range: Option<(Str, ScanValue, CmpOp)>,
    /// Non-negated `STARTS WITH` fused into a leading `EdgeIndexScan` as one encoded TEXT
    /// prefix interval; the original predicate stays residual exactly like the range bound.
    pub(super) indexed_prefix: Option<(Str, ScanValue)>,
    pub(super) edge_inline_property_predicate: Option<EdgeInlinePropertyPredicate>,
    pub(super) edge_inline_vector_predicate: Option<EdgeInlineVectorPredicate>,
    pub(super) skip_inline_prop: Option<String>,
    /// `None`: emit full `edge.where_clause`. `Some(predicates)` emits only these (empty = omit).
    pub(super) edge_where_override: Option<Vec<Expr>>,
}

pub(super) fn plan_edge_filter_fusion(
    edge_var: &str,
    edge: &EdgePattern,
    stats: Option<&dyn GraphStats>,
    allow_edge_inline_property_predicate: bool,
    where_conjuncts: &mut Vec<Expr>,
) -> EdgeFilterFusion {
    let mut out = EdgeFilterFusion::default();
    if allow_edge_inline_property_predicate
        && let Some((idx, pred)) =
            find_first_edge_inline_vector_predicate_in_conjunctions(where_conjuncts, edge_var)
    {
        where_conjuncts.remove(idx);
        out.edge_inline_vector_predicate = Some(pred);
        return out;
    }
    if allow_edge_inline_property_predicate && let Some(where_clause) = edge.where_clause.as_ref() {
        let mut conj = flatten_conjunction(where_clause);
        if let Some((idx, pred)) =
            find_first_edge_inline_vector_predicate_in_conjunctions(&conj, edge_var)
        {
            conj.remove(idx);
            out.edge_inline_vector_predicate = Some(pred);
            out.edge_where_override = Some(conj);
            return out;
        }
    }

    if allow_edge_inline_property_predicate
        && let Some((idx, pred)) =
            find_first_edge_inline_property_predicate_in_conjunctions(where_conjuncts, edge_var)
    {
        where_conjuncts.remove(idx);
        out.edge_inline_property_predicate = Some(pred);
        return out;
    }
    if allow_edge_inline_property_predicate && let Some(where_clause) = edge.where_clause.as_ref() {
        let mut conj = flatten_conjunction(where_clause);
        if let Some((idx, pred)) =
            find_first_edge_inline_property_predicate_in_conjunctions(&conj, edge_var)
        {
            conj.remove(idx);
            out.edge_inline_property_predicate = Some(pred);
            out.edge_where_override = Some(conj);
            return out;
        }
    }

    let Some(stats) = stats else {
        return out;
    };

    for p in &edge.properties {
        if stats.is_edge_property_indexed_for(
            extract_simple_label(&edge.label).as_deref(),
            &p.name,
            edge.direction,
        ) && let Some(sv) = anchor::scan_value_from_expr(&p.value)
        {
            out.indexed_equality = Some((p.name.clone().into(), sv));
            out.skip_inline_prop = Some(p.name.clone());
            strip_edge_var_prop_eq_from_where(where_conjuncts, edge_var, &p.name);
            out.edge_where_override = edge_where_after_fusing_prop(edge, edge_var, &p.name);
            return out;
        }
    }

    if let Some((idx, prop, sv)) = find_first_indexed_edge_eq_in_conjunctions(
        where_conjuncts,
        edge_var,
        extract_simple_label(&edge.label).as_deref(),
        edge.direction,
        stats,
    ) {
        where_conjuncts.remove(idx);
        out.indexed_equality = Some((prop.into(), sv));
        return out;
    }

    if let Some(where_clause) = edge.where_clause.as_ref() {
        let mut conj = flatten_conjunction(where_clause);
        if let Some((idx, prop, sv)) = find_first_indexed_edge_eq_in_conjunctions(
            &conj,
            edge_var,
            extract_simple_label(&edge.label).as_deref(),
            edge.direction,
            stats,
        ) {
            conj.remove(idx);
            out.indexed_equality = Some((prop.into(), sv));
            out.edge_where_override = Some(conj);
        }
    }

    // Scannable IN lists fuse symmetrically with equality: every single-value
    // equality wins first (above), then the first scannable indexed IN conjunct
    // lowers into one union-of-point-probes bound and is removed from the
    // residuals exactly like a fused equality. Additional IN conjuncts stay
    // residual; an AND of lists is never rewritten into one union.
    if out.indexed_equality.is_none() {
        if let Some((idx, prop, sv)) = find_first_indexed_edge_inlist_in_conjunctions(
            where_conjuncts,
            edge_var,
            extract_simple_label(&edge.label).as_deref(),
            edge.direction,
            stats,
        ) {
            where_conjuncts.remove(idx);
            out.indexed_equality = Some((prop.into(), sv));
            return out;
        }
        if let Some(where_clause) = edge.where_clause.as_ref() {
            let mut conj = flatten_conjunction(where_clause);
            if let Some((idx, prop, sv)) = find_first_indexed_edge_inlist_in_conjunctions(
                &conj,
                edge_var,
                extract_simple_label(&edge.label).as_deref(),
                edge.direction,
                stats,
            ) {
                conj.remove(idx);
                out.indexed_equality = Some((prop.into(), sv));
                out.edge_where_override = Some(conj);
            }
        }
    }

    // One-sided range fusion: the predicate stays in place (residual filter) so an
    // executor-side fallback for unsupported comparison domains remains correct.
    if out.indexed_equality.is_none() {
        let edge_label_binding = extract_simple_label(&edge.label);
        let edge_label = edge_label_binding.as_deref();
        if let Some((prop, sv, cmp)) = find_first_indexed_edge_range_in_conjunctions(
            where_conjuncts,
            edge_var,
            edge_label,
            edge.direction,
            stats,
        ) {
            out.indexed_range = Some((prop.into(), sv, cmp));
        } else if let Some(where_clause) = edge.where_clause.as_ref() {
            let conj = flatten_conjunction(where_clause);
            if let Some((prop, sv, cmp)) = find_first_indexed_edge_range_in_conjunctions(
                &conj,
                edge_var,
                edge_label,
                edge.direction,
                stats,
            ) {
                out.indexed_range = Some((prop.into(), sv, cmp));
            }
        }
    }

    // Text-prefix fusion mirrors the vertex contract and comes last (equality → IN →
    // range → prefix): one non-negated STARTS WITH on a range-indexed edge property
    // lowers into an encoded TEXT prefix interval while its predicate stays residual.
    // A non-negated `e.prop LIKE <Text literal>` with a non-empty escape-resolved
    // prefix anchors the same way (STARTS WITH wins when both match); the full
    // LIKE pattern stays residual for rechecking.
    #[cfg(feature = "cypher")]
    if out.indexed_equality.is_none() && out.indexed_range.is_none() {
        let edge_label_binding = extract_simple_label(&edge.label);
        let edge_label = edge_label_binding.as_deref();
        if let Some((prop, pattern)) = find_first_indexed_edge_prefix_in_conjunctions(
            where_conjuncts,
            edge_var,
            edge_label,
            edge.direction,
            stats,
        )
        .or_else(|| {
            find_first_indexed_edge_like_prefix_in_conjunctions(
                where_conjuncts,
                edge_var,
                edge_label,
                edge.direction,
                stats,
            )
        }) {
            out.indexed_prefix = Some((prop.into(), pattern));
        } else if let Some(where_clause) = edge.where_clause.as_ref() {
            let conj = flatten_conjunction(where_clause);
            if let Some((prop, pattern)) = find_first_indexed_edge_prefix_in_conjunctions(
                &conj,
                edge_var,
                edge_label,
                edge.direction,
                stats,
            )
            .or_else(|| {
                find_first_indexed_edge_like_prefix_in_conjunctions(
                    &conj,
                    edge_var,
                    edge_label,
                    edge.direction,
                    stats,
                )
            }) {
                out.indexed_prefix = Some((prop.into(), pattern));
            }
        }
    }

    out
}

fn find_first_edge_inline_property_predicate_in_conjunctions(
    _conjuncts: &[Expr],
    _edge_var: &str,
) -> Option<(usize, EdgeInlinePropertyPredicate)> {
    // The legacy `GLEAPH.WEIGHT(e) = value` fusion path has been removed.
    // Equality on an edge inline property is now evaluated as an ordinary expression predicate.
    None
}

fn find_first_edge_inline_vector_predicate_in_conjunctions(
    conjuncts: &[Expr],
    edge_var: &str,
) -> Option<(usize, EdgeInlineVectorPredicate)> {
    for (i, c) in conjuncts.iter().enumerate() {
        if let Some((v, pred)) = parse_gleaph_vector_predicate(c)
            && v == edge_var
        {
            return Some((i, pred));
        }
    }
    None
}

fn parse_gleaph_vector_predicate(expr: &Expr) -> Option<(String, EdgeInlineVectorPredicate)> {
    let ExprKind::Compare { left, op, right } = &expr.kind else {
        return None;
    };
    if let Some((edge_var, metric, query)) = gleaph_vector_call(left) {
        let threshold = anchor::scan_value_from_expr(right)?;
        if vector_metric_accepts_cmp(metric, *op) {
            return Some((
                edge_var,
                EdgeInlineVectorPredicate {
                    metric,
                    query,
                    op: *op,
                    threshold,
                },
            ));
        }
    }
    if let Some((edge_var, metric, query)) = gleaph_vector_call(right) {
        let flipped = flip_cmp_op(*op)?;
        let threshold = anchor::scan_value_from_expr(left)?;
        if vector_metric_accepts_cmp(metric, flipped) {
            return Some((
                edge_var,
                EdgeInlineVectorPredicate {
                    metric,
                    query,
                    op: flipped,
                    threshold,
                },
            ));
        }
    }
    None
}

fn vector_metric_accepts_cmp(metric: EdgeVectorMetric, op: CmpOp) -> bool {
    match metric {
        EdgeVectorMetric::L2Squared | EdgeVectorMetric::CosineDistance => {
            matches!(op, CmpOp::Lt | CmpOp::Le)
        }
        EdgeVectorMetric::Dot => matches!(op, CmpOp::Gt | CmpOp::Ge),
    }
}

fn gleaph_vector_call(expr: &Expr) -> Option<(String, EdgeVectorMetric, ScanValue)> {
    let ExprKind::FunctionCall {
        name,
        args,
        distinct,
    } = &expr.kind
    else {
        return None;
    };
    if *distinct || args.len() != 2 {
        return None;
    }
    let metric = if GLEAPH_VECTOR_L2_SQUARED.matches_ascii_case_insensitive(&name.parts) {
        EdgeVectorMetric::L2Squared
    } else if GLEAPH_VECTOR_COSINE_DISTANCE.matches_ascii_case_insensitive(&name.parts) {
        EdgeVectorMetric::CosineDistance
    } else if GLEAPH_VECTOR_DOT.matches_ascii_case_insensitive(&name.parts) {
        EdgeVectorMetric::Dot
    } else {
        return None;
    };
    let edge_var = edge_var_from_expr(&args[0])?;
    let query = anchor::scan_value_from_expr(&args[1])?;
    Some((edge_var, metric, query))
}

fn edge_var_from_expr(expr: &Expr) -> Option<String> {
    match &expr.kind {
        ExprKind::Variable(v) => Some(v.clone()),
        ExprKind::Paren(inner) => edge_var_from_expr(inner),
        _ => None,
    }
}

fn flip_cmp_op(op: CmpOp) -> Option<CmpOp> {
    Some(match op {
        CmpOp::Eq => CmpOp::Eq,
        CmpOp::Ne => CmpOp::Ne,
        CmpOp::Lt => CmpOp::Gt,
        CmpOp::Le => CmpOp::Ge,
        CmpOp::Gt => CmpOp::Lt,
        CmpOp::Ge => CmpOp::Le,
    })
}

fn find_first_indexed_edge_bound_in_conjunctions(
    conjuncts: &[Expr],
    edge_var: &str,
    edge_label: Option<&str>,
    edge_direction: gleaph_gql::types::EdgeDirection,
    stats: &dyn GraphStats,
    parse: fn(&Expr) -> Option<(String, String, ScanValue)>,
) -> Option<(usize, String, ScanValue)> {
    for (i, c) in conjuncts.iter().enumerate() {
        if let Some((v, p, sv)) = parse(c)
            && v == edge_var
            && stats.is_edge_property_indexed_for(edge_label, &p, edge_direction)
        {
            return Some((i, p, sv));
        }
    }
    None
}

fn find_first_indexed_edge_eq_in_conjunctions(
    conjuncts: &[Expr],
    edge_var: &str,
    edge_label: Option<&str>,
    edge_direction: gleaph_gql::types::EdgeDirection,
    stats: &dyn GraphStats,
) -> Option<(usize, String, ScanValue)> {
    find_first_indexed_edge_bound_in_conjunctions(
        conjuncts,
        edge_var,
        edge_label,
        edge_direction,
        stats,
        parse_edge_var_property_equality,
    )
}

fn find_first_indexed_edge_inlist_in_conjunctions(
    conjuncts: &[Expr],
    edge_var: &str,
    edge_label: Option<&str>,
    edge_direction: gleaph_gql::types::EdgeDirection,
    stats: &dyn GraphStats,
) -> Option<(usize, String, ScanValue)> {
    find_first_indexed_edge_bound_in_conjunctions(
        conjuncts,
        edge_var,
        edge_label,
        edge_direction,
        stats,
        parse_edge_var_property_inlist,
    )
}

pub(super) fn parse_edge_var_property_equality(expr: &Expr) -> Option<(String, String, ScanValue)> {
    if let ExprKind::Compare { left, op, right } = &expr.kind
        && *op == CmpOp::Eq
        && let Some((v, property)) = edge_property_access_path(left)
    {
        return anchor::scan_value_from_expr(right).map(|sv| (v.clone(), property.clone(), sv));
    }
    None
}

/// Parse a non-negated `e.prop IN [v1, v2, …]` whose left side is an edge
/// property access and whose every element is an index-scannable
/// literal/parameter. Negated (`NOT IN`) never parses because a probe union
/// cannot express exclusion.
pub(super) fn parse_edge_var_property_inlist(expr: &Expr) -> Option<(String, String, ScanValue)> {
    let (v, property) = anchor::extract_inlist_predicate(expr)?;
    // The extractor already enforced non-negation and per-element scannability;
    // rebuild the bound through the same lowering the vertex anchor uses.
    anchor::inlist_scan_value_from_expr(expr).map(|sv| (v, property, sv))
}

/// Parse `e.prop <cmp> <literal|$param>` with a one-sided range comparison; the property side may
/// also appear on the right (comparison flipped).
pub(super) fn parse_edge_var_property_range(
    expr: &Expr,
) -> Option<(String, String, ScanValue, CmpOp)> {
    if let ExprKind::Compare { left, op, right } = &expr.kind
        && matches!(op, CmpOp::Lt | CmpOp::Le | CmpOp::Gt | CmpOp::Ge)
    {
        if let Some((v, property)) = edge_property_access_path(left)
            && let Some(sv) = anchor::range_scan_value_from_expr(right)
        {
            return Some((v.clone(), property.clone(), sv, *op));
        }
        if let Some((v, property)) = edge_property_access_path(right)
            && let Some(sv) = anchor::range_scan_value_from_expr(left)
        {
            return Some((v.clone(), property.clone(), sv, anchor::reverse_cmp(*op)));
        }
    }
    None
}

pub(super) fn find_first_indexed_edge_range_in_conjunctions(
    conjuncts: &[Expr],
    edge_var: &str,
    edge_label: Option<&str>,
    edge_direction: gleaph_gql::types::EdgeDirection,
    stats: &dyn GraphStats,
) -> Option<(String, ScanValue, CmpOp)> {
    for c in conjuncts {
        if let Some((v, p, sv, cmp)) = parse_edge_var_property_range(c)
            && v == edge_var
            && stats.is_edge_property_range_indexed_for(edge_label, &p, edge_direction)
        {
            return Some((p, sv, cmp));
        }
    }
    None
}

/// Find `e.prop STARTS WITH <Text literal | $param>` on a range-indexed edge property.
/// The shared vertex extractor already rejects negation and every other
/// string-predicate kind; this wrapper adds the variable and index-membership gates.
#[cfg(feature = "cypher")]
pub(super) fn find_first_indexed_edge_prefix_in_conjunctions(
    conjuncts: &[Expr],
    edge_var: &str,
    edge_label: Option<&str>,
    edge_direction: gleaph_gql::types::EdgeDirection,
    stats: &dyn GraphStats,
) -> Option<(String, ScanValue)> {
    for c in conjuncts {
        if let Some((v, p, pattern)) = anchor::extract_string_prefix_predicate(c)
            && v == edge_var
            && stats.is_edge_property_range_indexed_for(edge_label, &p, edge_direction)
        {
            return Some((p, pattern));
        }
    }
    None
}

/// Find `e.prop LIKE <Text literal>` with a non-empty escape-resolved literal
/// prefix on a range-indexed edge property. LIKE-dedicated sibling of
/// [`find_first_indexed_edge_prefix_in_conjunctions`]: it reuses the shared
/// [`anchor::like_literal_prefix`] extraction (never ILIKE / `$param` / NOT LIKE /
/// leading-wildcard shapes) and applies the same variable, edge-label, and
/// index-membership gates, so ambiguous labels and unindexed properties stay
/// residual-only exactly like the STARTS WITH path.
#[cfg(feature = "cypher")]
pub(super) fn find_first_indexed_edge_like_prefix_in_conjunctions(
    conjuncts: &[Expr],
    edge_var: &str,
    edge_label: Option<&str>,
    edge_direction: gleaph_gql::types::EdgeDirection,
    stats: &dyn GraphStats,
) -> Option<(String, ScanValue)> {
    for c in conjuncts {
        if let Some((v, p, pattern)) = anchor::extract_like_prefix_predicate(c)
            && v == edge_var
            && stats.is_edge_property_range_indexed_for(edge_label, &p, edge_direction)
        {
            return Some((p, pattern));
        }
    }
    None
}

fn edge_property_access_path(expr: &Expr) -> Option<(String, String)> {
    match &expr.kind {
        ExprKind::PropertyAccess {
            expr: inner,
            property,
        } => {
            if let ExprKind::Variable(variable) = &inner.kind {
                return Some((variable.clone(), property.clone()));
            }
            let (variable, prefix) = edge_property_access_path(inner)?;
            Some((variable, format!("{prefix}.{property}")))
        }
        _ => None,
    }
}

fn strip_edge_var_prop_eq_from_where(where_conjuncts: &mut Vec<Expr>, edge_var: &str, prop: &str) {
    where_conjuncts.retain(|c| {
        !parse_edge_var_property_equality(c).is_some_and(|(v, p, _)| v == edge_var && p == prop)
    });
}

fn edge_where_after_fusing_prop(
    edge: &EdgePattern,
    edge_var: &str,
    fused_prop: &str,
) -> Option<Vec<Expr>> {
    edge.where_clause.as_ref()?;
    let mut conj = flatten_conjunction(edge.where_clause.as_ref().unwrap());
    let orig_len = conj.len();
    conj.retain(|c| {
        !parse_edge_var_property_equality(c)
            .is_some_and(|(v, p, _)| v == edge_var && p == fused_prop)
    });
    if conj.len() == orig_len {
        None
    } else {
        Some(conj)
    }
}

pub(super) fn emit_edge_inline_filters(
    edge_var: &str,
    edge: &EdgePattern,
    fusion: &EdgeFilterFusion,
    ops: &mut Vec<PlanOp>,
) {
    let filter_exprs: Vec<Expr> = edge
        .properties
        .iter()
        .filter(|p| fusion.skip_inline_prop.as_deref() != Some(p.name.as_str()))
        .map(|p| {
            Expr::new(ExprKind::Compare {
                left: Box::new(Expr::new(ExprKind::PropertyAccess {
                    expr: Box::new(Expr::new(ExprKind::Variable(edge_var.to_string()))),
                    property: p.name.clone(),
                })),
                op: CmpOp::Eq,
                right: Box::new(p.value.clone()),
            })
        })
        .collect();
    if !filter_exprs.is_empty() {
        ops.push(PlanOp::PropertyFilter {
            predicates: filter_exprs,
            stage: 0,
        });
    }

    match &fusion.edge_where_override {
        None => {
            if let Some(where_expr) = &edge.where_clause {
                ops.push(PlanOp::PropertyFilter {
                    predicates: flatten_conjunction(where_expr),
                    stage: 0,
                });
            }
        }
        Some(preds) if !preds.is_empty() => {
            ops.push(PlanOp::PropertyFilter {
                predicates: preds.clone(),
                stage: 0,
            });
        }
        Some(_) => {}
    }
}

pub(super) struct NodeScanInput<'a> {
    pub(super) node: &'a NodePattern,
    pub(super) where_conjuncts: &'a [Expr],
}

pub(super) fn emit_scan_for_node(
    var: &str,
    label: &Option<String>,
    input: NodeScanInput<'_>,
    stats: Option<&dyn GraphStats>,
    conditional_candidates: &[ConditionalScanCandidate],
    ops: &mut Vec<PlanOp>,
    annotations: &mut PlanAnnotations,
) {
    let scan_at = ops.len();
    let node_label = input.node.label.clone();
    emit_anchor_scan_for_node(
        var,
        label,
        input,
        stats,
        conditional_candidates,
        ops,
        annotations,
    );
    // A property index answers vertices of every label, so a labeled node anchored on one
    // keeps its label as a filter (a node scan carries the label itself).
    if let Some(label) = node_label
        && matches!(
            ops.get(scan_at),
            Some(PlanOp::IndexScan { .. } | PlanOp::IndexIntersection { .. })
        )
    {
        ops.push(PlanOp::PropertyFilter {
            predicates: vec![Expr::new(ExprKind::IsLabeled {
                expr: Box::new(Expr::var(var)),
                label,
                negated: false,
            })],
            stage: 0,
        });
    }
}

fn emit_anchor_scan_for_node(
    var: &str,
    label: &Option<String>,
    input: NodeScanInput<'_>,
    stats: Option<&dyn GraphStats>,
    conditional_candidates: &[ConditionalScanCandidate],
    ops: &mut Vec<PlanOp>,
    annotations: &mut PlanAnnotations,
) {
    // A drained full-text threshold conjunct turns this node's scan into a TextScan.
    // The seed is consumed exactly once; its conjunct is already gone from the residual
    // set, so emitting anything but the seeded scan would lose the predicate.
    if annotations
        .optimizer
        .text_seed
        .as_ref()
        .is_some_and(|seed| &*seed.variable == var)
    {
        let seed = annotations
            .optimizer
            .text_seed
            .take()
            .expect("text seed presence checked above");
        ops.push(PlanOp::TextScan {
            variable: Str::from(var),
            label: seed.label.clone(),
            property: seed.property.clone(),
            query: seed.query.clone(),
            mode: TextScanMode::Threshold {
                cmp: seed.cmp,
                bound: seed.bound.clone(),
            },
            property_projection: None,
        });
        return;
    }
    // Collect all equality predicates from inline properties and the inline WHERE clause.
    let mut equality_preds: Vec<(String, Expr)> = Vec::new();
    // Non-negated `var.prop IN […]` predicates that can lower into a union of
    // point probes.
    let mut inlist_preds: Vec<(String, Expr)> = Vec::new();
    // Non-negated `var.prop STARTS WITH <Text literal | $param>` predicates that
    // can lower into one encoded TEXT prefix interval, plus non-negated
    // `var.prop LIKE <Text literal>` predicates with a non-empty escape-resolved
    // literal prefix (vertex only; edge LIKE stays residual).
    #[cfg(feature = "cypher")]
    let mut string_prefix_preds: Vec<(String, Expr)> = Vec::new();
    for p in &input.node.properties {
        equality_preds.push((
            p.name.clone(),
            Expr::new(ExprKind::Compare {
                left: Box::new(Expr::new(ExprKind::PropertyAccess {
                    expr: Box::new(Expr::new(ExprKind::Variable(var.to_string()))),
                    property: p.name.clone(),
                })),
                op: CmpOp::Eq,
                right: Box::new(p.value.clone()),
            }),
        ));
    }
    if let Some(where_expr) = &input.node.where_clause {
        for c in flatten_conjunction(where_expr) {
            if let Some((v, prop)) = anchor::extract_equality_predicate(&c)
                && v == var
            {
                equality_preds.push((prop, c.clone()));
            }
        }
        for c in flatten_conjunction(where_expr) {
            if let Some((v, prop)) = anchor::extract_inlist_predicate(&c)
                && v == var
            {
                inlist_preds.push((prop, c.clone()));
            }
        }
        #[cfg(feature = "cypher")]
        for c in flatten_conjunction(where_expr) {
            if let Some((v, prop, _)) = anchor::extract_string_prefix_predicate(&c)
                .or_else(|| anchor::extract_like_prefix_predicate(&c))
                && v == var
            {
                string_prefix_preds.push((prop, c.clone()));
            }
        }
    }
    // A path-level WHERE clause is not attached to the individual NodePattern by the
    // parser. Keep its equality predicates available when an optimizer-selected node
    // anchor is lowered to an IndexScan; otherwise a literal such as
    // `WHERE u.user_id = 'alice'` is incorrectly replaced by `$user_id`.
    for c in input.where_conjuncts {
        if let Some((v, prop)) = anchor::extract_equality_predicate(c)
            && v == var
        {
            equality_preds.push((prop, c.clone()));
        }
        if let Some((v, prop)) = anchor::extract_inlist_predicate(c)
            && v == var
        {
            inlist_preds.push((prop, c.clone()));
        }
        #[cfg(feature = "cypher")]
        if let Some((v, prop, _)) = anchor::extract_string_prefix_predicate(c)
            .or_else(|| anchor::extract_like_prefix_predicate(c))
            && v == var
        {
            string_prefix_preds.push((prop, c.clone()));
        }
    }

    // Filter to indexed properties and build scan specs.
    let mut indexed_specs: Vec<IndexScanSpec> = Vec::new();
    if let Some(stats) = stats {
        for (prop, pred) in &equality_preds {
            if !stats.is_vertex_property_indexed(prop) {
                continue;
            }
            if let ExprKind::Compare { right, .. } = &pred.kind
                && let Some(sv) = anchor::scan_value_from_expr(right)
            {
                indexed_specs.push(IndexScanSpec {
                    property: prop.clone().into(),
                    value: sv,
                    cmp: CmpOp::Eq,
                });
            }
        }
    }

    if indexed_specs.len() >= 2 {
        ops.push(PlanOp::IndexIntersection {
            variable: Str::from(var),
            scans: indexed_specs,
            property_projection: None,
        });
        return;
    }

    if indexed_specs.len() == 1 {
        let spec = indexed_specs.into_iter().next().unwrap();
        ops.push(PlanOp::IndexScan {
            variable: Str::from(var),
            property: spec.property,
            value: spec.value,
            cmp: CmpOp::Eq,
            property_projection: None,
            ordered_by_sort: None,
        });
        return;
    }

    // A scannable IN-list predicate lowers into one union-of-point-probes
    // IndexScan. Only one leading scan may be emitted per variable, so a
    // single-value equality scan always wins and every additional IN predicate
    // stays enforced by its residual PropertyFilter (AND of lists is never
    // rewritten into the union).
    if let Some(stats) = stats {
        for (prop, pred) in &inlist_preds {
            if !stats.is_vertex_property_indexed(prop) {
                continue;
            }
            if let Some(value) = anchor::inlist_scan_value_from_expr(pred) {
                ops.push(PlanOp::IndexScan {
                    variable: Str::from(var),
                    property: prop.clone().into(),
                    value,
                    cmp: CmpOp::Eq,
                    property_projection: None,
                    ordered_by_sort: None,
                });
                return;
            }
        }
    }

    // A scannable STARTS WITH predicate lowers into one TEXT prefix interval
    // IndexScan, after equality and IN lists, as does a scannable LIKE (its
    // escape-resolved literal prefix becomes the TextPrefix bound while the
    // full LIKE pattern stays residual for rechecking). The original predicate
    // stays in the residual PropertyFilter so results never depend on the
    // index path, and negated or other string-predicate kinds never reach
    // this block.
    #[cfg(feature = "cypher")]
    if let Some(stats) = stats {
        for (prop, pred) in &string_prefix_preds {
            if !stats.is_vertex_property_range_indexed(prop) {
                continue;
            }
            if let Some((_, _, pattern)) = anchor::extract_string_prefix_predicate(pred)
                .or_else(|| anchor::extract_like_prefix_predicate(pred))
            {
                ops.push(PlanOp::IndexScan {
                    variable: Str::from(var),
                    property: prop.clone().into(),
                    value: ScanValue::TextPrefix(Box::new(pattern)),
                    cmp: CmpOp::Eq,
                    property_projection: None,
                    ordered_by_sort: None,
                });
                return;
            }
        }
    }

    // Anchor-selected range/index scan still matters when no inline indexed equality is present.
    if let Some(anchor) = &annotations.optimizer.anchor
        && &*anchor.variable == var
    {
        match &anchor.source {
            AnchorSource::PropertyEquality { property }
            | AnchorSource::InlinePropertyEquality { property } => {
                let scan_value = input
                    .node
                    .properties
                    .iter()
                    .find(|p| p.name == **property)
                    .map(|p| expr_to_scan_value(&p.value))
                    .or_else(|| {
                        input
                            .node
                            .where_clause
                            .as_ref()
                            .and_then(|w| find_equality_value_in_where(var, property, w))
                    })
                    .unwrap_or(ScanValue::Parameter(format!("${property}").into()));

                ops.push(PlanOp::IndexScan {
                    variable: Str::from(var),
                    property: property.clone(),
                    value: scan_value,
                    cmp: CmpOp::Eq,
                    property_projection: None,
                    ordered_by_sort: None,
                });
                return;
            }
            AnchorSource::PropertyRange {
                property,
                value,
                cmp,
            } => {
                ops.push(PlanOp::IndexScan {
                    variable: Str::from(var),
                    property: property.clone(),
                    value: value.clone(),
                    cmp: *cmp,
                    property_projection: None,
                    ordered_by_sort: None,
                });
                return;
            }
            AnchorSource::PropertyPrefix { property, pattern } => {
                ops.push(PlanOp::IndexScan {
                    variable: Str::from(var),
                    property: property.clone(),
                    value: ScanValue::TextPrefix(Box::new(pattern.clone())),
                    cmp: CmpOp::Eq,
                    property_projection: None,
                    ordered_by_sort: None,
                });
                return;
            }
            _ => {}
        }
    }

    // Check for conditional index scan candidates.
    let var_candidates: Vec<_> = conditional_candidates
        .iter()
        .filter(|c| &*c.variable == var)
        .cloned()
        .collect();
    if !var_candidates.is_empty() {
        ops.push(PlanOp::ConditionalIndexScan {
            candidates: var_candidates,
            fallback_label: label.as_ref().map(|s| NodeLabelRef::from(s.as_str())),
            fallback_variable: Str::from(var),
            property_projection: None,
        });
        return;
    }

    // Default: NodeScan.
    ops.push(PlanOp::NodeScan {
        variable: Str::from(var),
        label: label.as_ref().map(|s| NodeLabelRef::from(s.as_str())),
        property_projection: None,
    });
}

fn expr_to_scan_value(expr: &Expr) -> ScanValue {
    match &expr.kind {
        ExprKind::Literal(v) => ScanValue::Literal(v.clone()),
        ExprKind::Parameter(p) => ScanValue::Parameter(p.clone().into()),
        _ => ScanValue::Parameter(Str::from("?")),
    }
}

/// Find the value for `var.<property> = <value>` in an inline WHERE clause.
///
/// `property` may be a dotted leaf path (`stats.score`, ADR 0073), so the match goes
/// through the same nested-aware extractor as anchor selection instead of
/// pattern-matching a single access segment.
fn find_equality_value_in_where(var: &str, property: &str, where_expr: &Expr) -> Option<ScanValue> {
    let conjuncts = flatten_conjunction(where_expr);
    for conjunct in &conjuncts {
        if let ExprKind::Compare { left, op, right } = &conjunct.kind
            && *op == CmpOp::Eq
        {
            if let Some((v, prop)) = anchor::extract_property_access(left)
                && v == var
                && prop == property
            {
                return Some(expr_to_scan_value(right));
            }
            if let Some((v, prop)) = anchor::extract_property_access(right)
                && v == var
                && prop == property
            {
                return Some(expr_to_scan_value(left));
            }
        }
    }
    None
}
