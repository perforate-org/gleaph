//! Property projection for partial record hydration at scan, expand, and edge-bind operators.

use std::collections::BTreeSet;
use std::rc::Rc;

use gleaph_gql::ast::{Expr, ExprKind, LetBinding};

use crate::expr_children::for_each_immediate_child_expr;
use crate::plan::{AggregateSpec, PhysicalPlan, PlanOp, SetPlanItem, Str};

/// Walks the plan tree and fills projection fields on scan/expand/bind operators when safe.
pub fn apply_node_property_projections(ops: &mut [PlanOp]) {
    apply_recursive(ops, &[]);
}

#[derive(Clone)]
enum ScanProjectionPatch {
    Unchanged,
    FullProperties,
    Projected(Rc<[Str]>),
}

#[derive(Clone)]
struct OpProjectionPatch {
    vertex_scan: ScanProjectionPatch,
    edge_scan: ScanProjectionPatch,
    expand_edge: ScanProjectionPatch,
    expand_dst: ScanProjectionPatch,
    bind_near: ScanProjectionPatch,
    bind_far: ScanProjectionPatch,
}

impl OpProjectionPatch {
    fn noop() -> Self {
        Self {
            vertex_scan: ScanProjectionPatch::Unchanged,
            edge_scan: ScanProjectionPatch::Unchanged,
            expand_edge: ScanProjectionPatch::Unchanged,
            expand_dst: ScanProjectionPatch::Unchanged,
            bind_near: ScanProjectionPatch::Unchanged,
            bind_far: ScanProjectionPatch::Unchanged,
        }
    }

    /// All scan/expand/bind slots should use empty projected maps.
    fn all_empty() -> Self {
        Self {
            vertex_scan: ScanProjectionPatch::Projected(Rc::from(
                Vec::<Str>::new().into_boxed_slice(),
            )),
            edge_scan: ScanProjectionPatch::Projected(Rc::from(
                Vec::<Str>::new().into_boxed_slice(),
            )),
            expand_edge: ScanProjectionPatch::Projected(Rc::from(
                Vec::<Str>::new().into_boxed_slice(),
            )),
            expand_dst: ScanProjectionPatch::Projected(Rc::from(
                Vec::<Str>::new().into_boxed_slice(),
            )),
            bind_near: ScanProjectionPatch::Projected(Rc::from(
                Vec::<Str>::new().into_boxed_slice(),
            )),
            bind_far: ScanProjectionPatch::Projected(Rc::from(
                Vec::<Str>::new().into_boxed_slice(),
            )),
        }
    }
}

/// Collect binding names from later `PlanOp::Search` operators. A search binding must
/// remain a full vertex binding so the downstream inner join can resolve it.
fn collect_search_bindings(rest: &[PlanOp], tail: &[&[PlanOp]]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    fn scan_physical(plan: &PhysicalPlan, out: &mut BTreeSet<String>) {
        scan(&plan.ops, out);
    }
    fn scan(ops: &[PlanOp], out: &mut BTreeSet<String>) {
        for op in ops {
            if let PlanOp::Search { binding, .. } = op {
                out.insert(binding.to_string());
            }
            match op {
                PlanOp::OptionalMatch { sub_plan } => scan(sub_plan, out),
                PlanOp::HashJoin { left, right, .. }
                | PlanOp::CartesianProduct { left, right, .. } => {
                    scan(left, out);
                    scan(right, out);
                }
                PlanOp::SetOperation { right, .. } => scan_physical(right, out),
                PlanOp::InlineProcedureCall { sub_plan, .. } => scan_physical(sub_plan, out),
                PlanOp::UseGraph {
                    sub_plan: Some(sub),
                    ..
                } => scan(sub, out),
                _ => {}
            }
        }
    }
    scan(rest, &mut out);
    for seg in tail {
        scan(seg, &mut out);
    }
    out
}

/// Collect scored variables of later `TextScan` operators, plus the variables of
/// bare `text_score(v.prop, Q)` calls projected by later `Project` columns. A
/// candidate barrier (`TextScan` after a traversal prefix) is executed by keying
/// TEXT candidates off `ELEMENT_ID(variable)`, so the prefix binding must remain
/// a full vertex binding even when the original `RETURN` only reads properties —
/// a projected record drops identity. The `Project` half matters for two-variable
/// dual scoring: the second variable never lowers to a `TextScan` (its call stays
/// a residual column), yet the Router still keys the second TEXT round trip off
/// its element id. Only the bare-call form is collected — wrapped calls never
/// reach a Router barrier (the shape gate rejects them), so protecting them
/// would only force hydration. Deliberately conservative like the collectors
/// below: an extra member only forces full hydration for that slot, never
/// changes results.
fn collect_text_barrier_bindings(rest: &[PlanOp], tail: &[&[PlanOp]]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    fn bare_scored_variable(expr: &Expr) -> Option<&str> {
        let ExprKind::FunctionCall { name, args, .. } = &expr.kind else {
            return None;
        };
        if name.parts.len() != 1 || !name.parts[0].eq_ignore_ascii_case("text_score") {
            return None;
        }
        let [target, _] = args.as_slice() else {
            return None;
        };
        let ExprKind::PropertyAccess { expr, .. } = &target.kind else {
            return None;
        };
        match &expr.kind {
            ExprKind::Variable(variable) => Some(variable.as_ref()),
            _ => None,
        }
    }
    fn scan_physical(plan: &PhysicalPlan, out: &mut BTreeSet<String>) {
        scan(&plan.ops, out);
    }
    fn scan(ops: &[PlanOp], out: &mut BTreeSet<String>) {
        for op in ops {
            if let PlanOp::TextScan { variable, .. } = op {
                out.insert(variable.to_string());
            }
            if let PlanOp::Project { columns, .. } = op {
                for col in columns {
                    if let Some(variable) = bare_scored_variable(&col.expr) {
                        out.insert(variable.to_string());
                    }
                }
            }
            match op {
                PlanOp::OptionalMatch { sub_plan } => scan(sub_plan, out),
                PlanOp::HashJoin { left, right, .. }
                | PlanOp::CartesianProduct { left, right, .. } => {
                    scan(left, out);
                    scan(right, out);
                }
                PlanOp::SetOperation { right, .. } => scan_physical(right, out),
                PlanOp::InlineProcedureCall { sub_plan, .. } => scan_physical(sub_plan, out),
                PlanOp::UseGraph {
                    sub_plan: Some(sub),
                    ..
                } => scan(sub, out),
                _ => {}
            }
        }
    }
    scan(rest, &mut out);
    for seg in tail {
        scan(seg, &mut out);
    }
    out
}

/// Collect variables used as the source or destination of a later traversal
/// (`Expand`, `ExpandFilter`, or `ShortestPath`). Those bindings must remain
/// full vertex bindings so the executor can resolve them against the local CSR.
fn collect_traversal_source_bindings(rest: &[PlanOp], tail: &[&[PlanOp]]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    fn scan_physical(plan: &PhysicalPlan, out: &mut BTreeSet<String>) {
        scan(&plan.ops, out);
    }
    fn scan(ops: &[PlanOp], out: &mut BTreeSet<String>) {
        for op in ops {
            match op {
                PlanOp::Expand { src, .. } | PlanOp::ExpandFilter { src, .. } => {
                    out.insert(src.to_string());
                }
                PlanOp::ShortestPath { src, dst, .. } => {
                    out.insert(src.to_string());
                    out.insert(dst.to_string());
                }
                PlanOp::OptionalMatch { sub_plan } => scan(sub_plan, out),
                PlanOp::HashJoin { left, right, .. }
                | PlanOp::CartesianProduct { left, right, .. } => {
                    scan(left, out);
                    scan(right, out);
                }
                PlanOp::SetOperation { right, .. } => scan_physical(right, out),
                PlanOp::InlineProcedureCall { sub_plan, .. } => scan_physical(sub_plan, out),
                PlanOp::UseGraph {
                    sub_plan: Some(sub),
                    ..
                } => scan(sub, out),
                _ => {}
            }
        }
    }
    scan(rest, &mut out);
    for seg in tail {
        scan(seg, &mut out);
    }
    out
}

/// Collect variables whose graph-element identity is consumed by downstream
/// expressions outside of pure property access (`v.prop`).
///
/// Every `ExprKind::Variable(v)` occurrence counts except when it is the direct
/// subject of a `PropertyAccess`: a property read resolves against the projected
/// record, while label checks (`IsLabeled`), element functions (`Labels`, `Nodes`,
/// `Edges`, `Source`, `Destination`, `ElementId`), generic function arguments, and
/// bare references need the original vertex/edge binding. Deliberately
/// conservative: an extra member only forces full hydration for that slot, never
/// changes results.
fn collect_entity_used_bindings(exprs: &[&Expr]) -> BTreeSet<String> {
    fn walk(expr: &Expr, out: &mut BTreeSet<String>) {
        match &expr.kind {
            // A chained base (`v.a.b`) still roots at a property access, so only a
            // direct variable subject is exempt from entity usage.
            ExprKind::PropertyAccess { expr: base, .. }
                if matches!(&base.kind, ExprKind::Variable(_)) => {}
            ExprKind::Variable(v) => {
                out.insert(v.clone());
            }
            _ => for_each_immediate_child_expr(expr, |c| walk(c, out)),
        }
    }
    let mut out = BTreeSet::new();
    for e in exprs {
        walk(e, &mut out);
    }
    out
}

fn apply_recursive(ops: &mut [PlanOp], tail: &[&[PlanOp]]) {
    let n = ops.len();
    let mut patches: Vec<OpProjectionPatch> = Vec::with_capacity(n);
    for i in 0..n {
        let mut expr_refs = Vec::new();
        for op in &ops[i + 1..] {
            collect_exprs_from_op_deep(op, &mut expr_refs);
        }
        for seg in tail {
            for op in *seg {
                collect_exprs_from_op_deep(op, &mut expr_refs);
            }
        }
        let search_bindings = collect_search_bindings(&ops[i + 1..], tail);
        let traversal_source_bindings = collect_traversal_source_bindings(&ops[i + 1..], tail);
        let text_barrier_bindings = collect_text_barrier_bindings(&ops[i + 1..], tail);
        let entity_used_bindings = collect_entity_used_bindings(&expr_refs);
        let patch = if projection_inference_may_be_needed(&ops[i], &expr_refs) {
            op_projection_patch(
                &ops[i],
                &expr_refs,
                &search_bindings,
                &traversal_source_bindings,
                &text_barrier_bindings,
                &entity_used_bindings,
            )
        } else {
            OpProjectionPatch::all_empty()
        };
        patches.push(patch);
    }
    for i in 0..n {
        apply_op_projection_patch(&mut ops[i], &patches[i]);
    }

    for i in 0..n {
        let (before, after) = ops.split_at_mut(i + 1);
        let op = &mut before[i];
        let parent_rest: &[PlanOp] = after;
        match op {
            PlanOp::HashJoin { left, right, .. } => {
                apply_recursive(left, &[right.as_slice(), parent_rest]);
                apply_recursive(right, &[parent_rest]);
            }
            PlanOp::CartesianProduct { left, right } => {
                apply_recursive(left, &[right.as_slice(), parent_rest]);
                apply_recursive(right, &[parent_rest]);
            }
            PlanOp::OptionalMatch { sub_plan } => {
                apply_recursive(sub_plan, &[parent_rest]);
            }
            PlanOp::InlineProcedureCall { sub_plan, .. } => {
                apply_recursive(&mut sub_plan.ops, &[]);
            }
            PlanOp::SetOperation { right, .. } => {
                apply_recursive(&mut right.ops, &[]);
            }
            PlanOp::UseGraph {
                sub_plan: Some(sp), ..
            } => {
                apply_recursive(sp, &[]);
            }
            _ => {}
        }
    }
}

fn infer_vertex_scan_patch(exprs: &[&Expr], var: &str) -> ScanProjectionPatch {
    match infer_projection_names(exprs, var) {
        None => ScanProjectionPatch::FullProperties,
        Some(set) => ScanProjectionPatch::Projected(names_to_rc(set)),
    }
}

fn indexed_entity_scan_patch(
    exprs: &[&Expr],
    var: &str,
    index_property: &str,
) -> ScanProjectionPatch {
    match infer_projection_names(exprs, var) {
        None => ScanProjectionPatch::FullProperties,
        Some(mut set) => {
            set.insert(index_property.to_string());
            ScanProjectionPatch::Projected(names_to_rc(set))
        }
    }
}

fn merge_index_property_into_patch(
    patch: ScanProjectionPatch,
    index_property: &str,
) -> ScanProjectionPatch {
    match patch {
        ScanProjectionPatch::Unchanged | ScanProjectionPatch::FullProperties => patch,
        ScanProjectionPatch::Projected(rc) => {
            let mut set: BTreeSet<String> =
                rc.iter().map(std::string::ToString::to_string).collect();
            set.insert(index_property.to_string());
            ScanProjectionPatch::Projected(names_to_rc(set))
        }
    }
}

fn expand_edge_patch(
    exprs: &[&Expr],
    edge_var: &str,
    indexed_property: Option<&str>,
) -> ScanProjectionPatch {
    let mut patch = infer_vertex_scan_patch(exprs, edge_var);
    if let Some(prop) = indexed_property {
        patch = merge_index_property_into_patch(patch, prop);
    }
    patch
}

fn op_projection_patch(
    op: &PlanOp,
    exprs: &[&Expr],
    search_bindings: &BTreeSet<String>,
    traversal_source_bindings: &BTreeSet<String>,
    text_barrier_bindings: &BTreeSet<String>,
    entity_used_bindings: &BTreeSet<String>,
) -> OpProjectionPatch {
    let must_remain_vertex = |var: &str| {
        search_bindings.contains(var)
            || traversal_source_bindings.contains(var)
            || text_barrier_bindings.contains(var)
            || entity_used_bindings.contains(var)
    };

    let mut p = OpProjectionPatch::noop();
    match op {
        PlanOp::NodeScan { variable, .. } => {
            p.vertex_scan = if must_remain_vertex(variable.as_ref()) {
                ScanProjectionPatch::FullProperties
            } else {
                infer_vertex_scan_patch(exprs, variable.as_ref())
            };
        }
        PlanOp::IndexScan {
            variable, property, ..
        } => {
            p.vertex_scan = if must_remain_vertex(variable.as_ref()) {
                ScanProjectionPatch::FullProperties
            } else {
                indexed_entity_scan_patch(exprs, variable.as_ref(), property.as_ref())
            };
        }
        PlanOp::IndexIntersection {
            variable, scans, ..
        } => {
            p.vertex_scan = if must_remain_vertex(variable.as_ref()) {
                ScanProjectionPatch::FullProperties
            } else {
                match infer_projection_names(exprs, variable.as_ref()) {
                    None => ScanProjectionPatch::FullProperties,
                    Some(mut set) => {
                        for s in scans {
                            set.insert(s.property.to_string());
                        }
                        ScanProjectionPatch::Projected(names_to_rc(set))
                    }
                }
            };
        }
        PlanOp::ConditionalIndexScan {
            fallback_variable, ..
        } => {
            p.vertex_scan = if must_remain_vertex(fallback_variable.as_ref()) {
                ScanProjectionPatch::FullProperties
            } else {
                infer_vertex_scan_patch(exprs, fallback_variable.as_ref())
            };
        }
        PlanOp::EdgeIndexScan {
            variable, property, ..
        } => {
            p.edge_scan = if must_remain_vertex(variable.as_ref()) {
                ScanProjectionPatch::FullProperties
            } else {
                indexed_entity_scan_patch(exprs, variable.as_ref(), property.as_ref())
            };
        }
        PlanOp::Expand {
            edge,
            dst,
            indexed_edge_equality,
            ..
        } => {
            let idx_prop = indexed_edge_equality
                .as_ref()
                .map(|(prop, _)| prop.as_ref());
            p.expand_edge = if must_remain_vertex(edge.as_ref()) {
                ScanProjectionPatch::FullProperties
            } else {
                expand_edge_patch(exprs, edge.as_ref(), idx_prop)
            };
            p.expand_dst = if must_remain_vertex(dst.as_ref()) {
                ScanProjectionPatch::FullProperties
            } else {
                infer_vertex_scan_patch(exprs, dst.as_ref())
            };
        }
        PlanOp::ExpandFilter {
            edge,
            dst,
            indexed_edge_equality,
            dst_filter,
            ..
        } => {
            let idx_prop = indexed_edge_equality
                .as_ref()
                .map(|(prop, _)| prop.as_ref());
            p.expand_edge = if must_remain_vertex(edge.as_ref()) {
                ScanProjectionPatch::FullProperties
            } else {
                expand_edge_patch(exprs, edge.as_ref(), idx_prop)
            };
            let mut dst_exprs: Vec<&Expr> = dst_filter.iter().collect();
            dst_exprs.extend(exprs.iter().copied());
            p.expand_dst = if must_remain_vertex(dst.as_ref()) {
                ScanProjectionPatch::FullProperties
            } else {
                infer_vertex_scan_patch(&dst_exprs, dst.as_ref())
            };
        }
        PlanOp::EdgeBindEndpoints { near, far, .. } => {
            p.bind_near = if must_remain_vertex(near.as_ref()) {
                ScanProjectionPatch::FullProperties
            } else {
                infer_vertex_scan_patch(exprs, near.as_ref())
            };
            p.bind_far = if must_remain_vertex(far.as_ref()) {
                ScanProjectionPatch::FullProperties
            } else {
                infer_vertex_scan_patch(exprs, far.as_ref())
            };
        }
        _ => {}
    }
    p
}

fn apply_projection_slot(slot: &mut Option<Rc<[Str]>>, patch: &ScanProjectionPatch) {
    match patch {
        ScanProjectionPatch::Unchanged => {}
        ScanProjectionPatch::FullProperties => *slot = None,
        ScanProjectionPatch::Projected(rc) => *slot = Some(rc.clone()),
    }
}

fn apply_op_projection_patch(op: &mut PlanOp, patch: &OpProjectionPatch) {
    match &patch.vertex_scan {
        ScanProjectionPatch::Unchanged => {}
        ScanProjectionPatch::FullProperties => {
            if let PlanOp::NodeScan {
                property_projection,
                ..
            }
            | PlanOp::IndexScan {
                property_projection,
                ..
            }
            | PlanOp::IndexIntersection {
                property_projection,
                ..
            }
            | PlanOp::ConditionalIndexScan {
                property_projection,
                ..
            } = op
            {
                *property_projection = None;
            }
        }
        ScanProjectionPatch::Projected(rc) => {
            if let PlanOp::NodeScan {
                property_projection,
                ..
            }
            | PlanOp::IndexScan {
                property_projection,
                ..
            }
            | PlanOp::IndexIntersection {
                property_projection,
                ..
            }
            | PlanOp::ConditionalIndexScan {
                property_projection,
                ..
            } = op
            {
                *property_projection = Some(rc.clone());
            }
        }
    }

    if let PlanOp::EdgeIndexScan {
        property_projection,
        ..
    } = op
    {
        apply_projection_slot(property_projection, &patch.edge_scan);
    }

    match op {
        PlanOp::Expand {
            edge_property_projection,
            dst_property_projection,
            ..
        }
        | PlanOp::ExpandFilter {
            edge_property_projection,
            dst_property_projection,
            ..
        } => {
            apply_projection_slot(edge_property_projection, &patch.expand_edge);
            apply_projection_slot(dst_property_projection, &patch.expand_dst);
        }
        PlanOp::EdgeBindEndpoints {
            near_property_projection,
            far_property_projection,
            ..
        } => {
            apply_projection_slot(near_property_projection, &patch.bind_near);
            apply_projection_slot(far_property_projection, &patch.bind_far);
        }
        _ => {}
    }
}

fn infer_projection_names(exprs: &[&Expr], var: &str) -> Option<BTreeSet<String>> {
    for e in exprs {
        if var_used_as_non_property_receiver(e, var) {
            return None;
        }
    }
    let mut out = BTreeSet::new();
    for e in exprs {
        collect_property_names_on_var(e, var, &mut out);
    }
    Some(out)
}

fn names_to_rc(names: BTreeSet<String>) -> Rc<[Str]> {
    let v: Vec<Str> = names.into_iter().map(Str::from).collect();
    Rc::from(v.into_boxed_slice())
}

fn var_used_as_non_property_receiver(expr: &Expr, var: &str) -> bool {
    match &expr.kind {
        ExprKind::PropertyAccess { expr: base, .. } => {
            if matches!(&base.kind, ExprKind::Variable(v) if v == var) {
                false
            } else {
                var_used_as_non_property_receiver(base, var)
            }
        }
        ExprKind::Variable(v) => v == var,
        ExprKind::IsLabeled { .. } => false,
        _ => {
            let mut any = false;
            for_each_immediate_child_expr(expr, |c| {
                any |= var_used_as_non_property_receiver(c, var);
            });
            any
        }
    }
}

fn collect_property_names_on_var(expr: &Expr, var: &str, out: &mut BTreeSet<String>) {
    match &expr.kind {
        ExprKind::PropertyAccess {
            expr: base,
            property,
        } => {
            if matches!(&base.kind, ExprKind::Variable(v) if v == var) {
                // Only the immediate property on the graph variable is a graph property.
                // Nested suffixes such as `e.stats.score` resolve against the returned record.
                out.insert(property.clone());
            } else {
                // The property chain is rooted somewhere else; keep walking in case a deeper
                // base still resolves to the target variable.
                collect_property_names_on_var(base, var, out);
            }
        }
        _ => {
            for_each_immediate_child_expr(expr, |c| {
                collect_property_names_on_var(c, var, out);
            });
        }
    }
}

/// True when downstream expressions or this op may reference record properties, so inference
/// should run. Otherwise we skip per-variable walks and apply full-property hydration.
fn projection_inference_may_be_needed(op: &PlanOp, suffix_exprs: &[&Expr]) -> bool {
    if !suffix_exprs.is_empty() {
        return true;
    }
    if expr_list_contains_property_access(suffix_exprs) {
        return true;
    }
    match op {
        PlanOp::Expand {
            indexed_edge_equality,
            ..
        } => indexed_edge_equality.is_some(),
        PlanOp::ExpandFilter {
            indexed_edge_equality,
            dst_filter,
            ..
        } => {
            indexed_edge_equality.is_some() || dst_filter.iter().any(expr_contains_property_access)
        }
        _ => false,
    }
}

fn expr_list_contains_property_access(exprs: &[&Expr]) -> bool {
    exprs.iter().any(|e| expr_contains_property_access(e))
}

fn expr_contains_property_access(expr: &Expr) -> bool {
    if matches!(expr.kind, ExprKind::PropertyAccess { .. }) {
        return true;
    }
    let mut any = false;
    for_each_immediate_child_expr(expr, |c| {
        any |= expr_contains_property_access(c);
    });
    any
}

fn collect_exprs_from_op_deep<'a>(op: &'a PlanOp, out: &mut Vec<&'a Expr>) {
    match op {
        PlanOp::PropertyFilter { predicates, .. } => {
            for p in predicates {
                out.push(p);
            }
        }
        PlanOp::ExpandFilter { dst_filter, .. } => {
            for p in dst_filter {
                out.push(p);
            }
        }
        PlanOp::Project { columns, .. } | PlanOp::Materialize { columns, .. } => {
            for c in columns {
                out.push(&c.expr);
            }
        }
        PlanOp::Aggregate {
            group_by,
            aggregates,
        } => {
            for e in group_by {
                out.push(e);
            }
            for a in aggregates {
                push_aggregate_exprs(a, out);
            }
        }
        PlanOp::Sort { order_by } => {
            for item in &order_by.items {
                out.push(&item.expr);
            }
        }
        PlanOp::Limit { count, offset } => {
            if let Some(e) = count {
                out.push(e);
            }
            if let Some(e) = offset {
                out.push(e);
            }
        }
        PlanOp::TopK {
            order_by,
            k,
            offset,
        } => {
            for item in &order_by.items {
                out.push(&item.expr);
            }
            out.push(k);
            if let Some(e) = offset {
                out.push(e);
            }
        }
        PlanOp::Let { bindings } => {
            for b in bindings {
                push_let_binding_exprs(b, out);
            }
        }
        PlanOp::For { list, .. } => {
            out.push(list);
        }
        PlanOp::Filter { condition } => {
            out.push(condition);
        }
        PlanOp::Search { provider, .. } => {
            out.push(provider.query());
            out.push(provider.limit());
            if let Some(filter) = provider.filter() {
                out.push(filter);
            }
        }
        PlanOp::CallProcedure { args, .. } => {
            for a in args {
                out.push(a);
            }
        }
        PlanOp::InsertVertex { properties, .. } => {
            for p in properties {
                out.push(&p.value);
            }
        }
        PlanOp::InsertEdge { properties, .. } => {
            for p in properties {
                out.push(&p.value);
            }
        }
        PlanOp::SetProperties { items } => {
            for item in items {
                if let SetPlanItem::Property { value, .. }
                | SetPlanItem::AllProperties { value, .. } = item
                {
                    out.push(value);
                }
            }
        }
        PlanOp::RemoveProperties { .. } => {}
        PlanOp::InlineProcedureCall { sub_plan, .. } => {
            collect_exprs_from_ops_slice(&sub_plan.ops, out);
        }
        PlanOp::HashJoin { left, right, .. } => {
            collect_exprs_from_ops_slice(left, out);
            collect_exprs_from_ops_slice(right, out);
        }
        PlanOp::CartesianProduct { left, right } => {
            collect_exprs_from_ops_slice(left, out);
            collect_exprs_from_ops_slice(right, out);
        }
        PlanOp::OptionalMatch { sub_plan } => {
            collect_exprs_from_ops_slice(sub_plan, out);
        }
        PlanOp::UseGraph {
            sub_plan: Some(sp), ..
        } => {
            collect_exprs_from_ops_slice(sp, out);
        }
        PlanOp::SetOperation { right, .. } => {
            collect_exprs_from_ops_slice(&right.ops, out);
        }
        _ => {}
    }
}

fn push_aggregate_exprs<'a>(a: &'a AggregateSpec, out: &mut Vec<&'a Expr>) {
    if let Some(e) = &a.expr {
        out.push(e);
    }
    if let Some(e) = &a.expr2 {
        out.push(e);
    }
    if let Some(e) = &a.filter {
        out.push(e);
    }
    if let Some(ob) = &a.order_by {
        for item in &ob.items {
            out.push(&item.expr);
        }
    }
}

fn push_let_binding_exprs<'a>(b: &'a LetBinding, out: &mut Vec<&'a Expr>) {
    out.push(&b.value);
}

fn collect_exprs_from_ops_slice<'a>(ops: &'a [PlanOp], out: &mut Vec<&'a Expr>) {
    for op in ops {
        collect_exprs_from_op_deep(op, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gleaph_gql::ast::Expr;
    use gleaph_gql::types::EdgeDirection;

    #[test]
    fn text_barrier_bindings_cover_projected_residual_calls() {
        // The second variable of a two-variable dual score never lowers to a
        // TextScan — its bare call stays a residual Project column — yet the
        // Router keys the second TEXT round trip off its element id, so the
        // binding must stay a vertex here.
        let scored = |variable: &str| {
            Expr::new(ExprKind::FunctionCall {
                name: gleaph_gql::ast::ObjectName::simple("text_score"),
                args: vec![
                    Expr::new(ExprKind::PropertyAccess {
                        expr: Box::new(Expr::new(ExprKind::Variable(variable.into()))),
                        property: "text".into(),
                    }),
                    Expr::new(ExprKind::Literal(gleaph_gql::Value::Text("q".into()))),
                ],
                distinct: false,
            })
        };
        let project = PlanOp::Project {
            columns: vec![crate::plan::ProjectColumn {
                expr: scored("s"),
                alias: Some("s2".into()),
            }],
            distinct: false,
        };
        let got = collect_text_barrier_bindings(&[project], &[]);
        assert!(
            got.contains("s"),
            "bare residual call variable is protected"
        );
        // A wrapped call never reaches a Router barrier (the shape gate
        // rejects it), so it must not force hydration.
        let wrapped = PlanOp::Project {
            columns: vec![crate::plan::ProjectColumn {
                expr: Expr::new(ExprKind::BinaryOp {
                    op: gleaph_gql::ast::BinaryOp::Add,
                    left: Box::new(scored("w")),
                    right: Box::new(Expr::new(ExprKind::Literal(gleaph_gql::Value::Float64(
                        1.0,
                    )))),
                }),
                alias: Some("s2".into()),
            }],
            distinct: false,
        };
        let got = collect_text_barrier_bindings(&[wrapped], &[]);
        assert!(!got.contains("w"), "wrapped calls stay unprotected");
    }

    #[test]
    fn projection_includes_property_access_only() {
        let q = Expr::new(ExprKind::PropertyAccess {
            expr: Box::new(Expr::new(ExprKind::Variable("n".into()))),
            property: "score".into(),
        });
        let names = infer_projection_names(&[&q], "n").expect("subset");
        assert!(names.contains("score"));
    }

    #[test]
    fn whole_node_disables_projection() {
        let q = Expr::new(ExprKind::Variable("n".into()));
        assert!(infer_projection_names(&[&q], "n").is_none());
    }

    #[test]
    fn nested_property_chain_collects_only_immediate_graph_property() {
        let q = Expr::new(ExprKind::PropertyAccess {
            expr: Box::new(Expr::new(ExprKind::PropertyAccess {
                expr: Box::new(Expr::new(ExprKind::Variable("e".into()))),
                property: "stats".into(),
            })),
            property: "score".into(),
        });
        let names = infer_projection_names(&[&q], "e").expect("subset");
        assert!(names.contains("stats"));
        assert!(
            !names.contains("score"),
            "record suffix must not be a graph property"
        );
    }

    #[test]
    fn ordinary_scalar_property_still_collected() {
        let q = Expr::new(ExprKind::PropertyAccess {
            expr: Box::new(Expr::new(ExprKind::Variable("e".into()))),
            property: "distance".into(),
        });
        let names = infer_projection_names(&[&q], "e").expect("subset");
        assert!(names.contains("distance"));
    }

    #[test]
    fn empty_collected_property_set_still_projects_empty_map() {
        assert!(matches!(
            infer_vertex_scan_patch(&[], "n"),
            ScanProjectionPatch::Projected(rc) if rc.is_empty()
        ));
    }

    #[test]
    fn is_labeled_residual_keeps_bind_endpoint_slot_full() {
        // GAP-2026-08-24-004: IsLabeled(b) consumes vertex identity even when
        // RETURN b.name only reads a property; the far slot must stay hydrated.
        let labeled_b = Expr::new(ExprKind::IsLabeled {
            expr: Box::new(Expr::new(ExprKind::Variable("b".into()))),
            label: gleaph_gql::types::LabelExpr::Name("Y".into()),
            negated: false,
        });
        let b_name = Expr::new(ExprKind::PropertyAccess {
            expr: Box::new(Expr::new(ExprKind::Variable("b".into()))),
            property: "name".into(),
        });
        let bind = |far_projection| PlanOp::EdgeBindEndpoints {
            edge: "e".into(),
            near: "__anon_near".into(),
            far: "b".into(),
            direction: EdgeDirection::PointingRight,
            label: None,
            near_property_projection: None,
            far_property_projection: far_projection,
            hop_aux_binding: None,
        };
        let mut ops = vec![
            bind(None),
            PlanOp::PropertyFilter {
                predicates: vec![labeled_b],
                stage: 0,
            },
            PlanOp::Project {
                columns: vec![crate::plan::ProjectColumn {
                    expr: b_name,
                    alias: Some("name".into()),
                }],
                distinct: false,
            },
        ];
        apply_node_property_projections(&mut ops);
        let PlanOp::EdgeBindEndpoints {
            far_property_projection,
            ..
        } = &ops[0]
        else {
            panic!("expected EdgeBindEndpoints")
        };
        assert!(
            far_property_projection.is_none(),
            "trailing IsLabeled(b) must veto the far projection"
        );

        // Positive control: without the label residual the projection stays on.
        let mut ops = vec![
            bind(None),
            PlanOp::Project {
                columns: vec![crate::plan::ProjectColumn {
                    expr: Expr::new(ExprKind::PropertyAccess {
                        expr: Box::new(Expr::new(ExprKind::Variable("b".into()))),
                        property: "name".into(),
                    }),
                    alias: Some("name".into()),
                }],
                distinct: false,
            },
        ];
        apply_node_property_projections(&mut ops);
        let PlanOp::EdgeBindEndpoints {
            far_property_projection,
            ..
        } = &ops[0]
        else {
            panic!("expected EdgeBindEndpoints")
        };
        assert!(
            matches!(far_property_projection, Some(rc) if rc.iter().any(|s| s.as_ref() == "name")),
            "property-only endpoint must still project name"
        );
    }

    #[test]
    fn no_downstream_expressions_project_empty_expand_maps() {
        let mut ops = vec![
            PlanOp::NodeScan {
                variable: "a".into(),
                label: Some("Person".into()),
                property_projection: None,
            },
            PlanOp::Expand {
                src: "a".into(),
                edge: "e".into(),
                dst: "b".into(),
                direction: EdgeDirection::PointingRight,
                label: Some("KNOWS".into()),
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
        ];
        apply_node_property_projections(&mut ops);
        let PlanOp::Expand {
            edge_property_projection,
            dst_property_projection,
            ..
        } = &ops[1]
        else {
            panic!("expected Expand");
        };
        assert!(matches!(edge_property_projection, Some(rc) if rc.is_empty()));
        assert!(matches!(dst_property_projection, Some(rc) if rc.is_empty()));
    }

    #[test]
    fn downstream_expandfilter_source_keeps_destination_vertex_full() {
        use crate::plan::EdgeLabelRef;
        use gleaph_gql::types::LabelExpr;

        let mut ops = vec![
            PlanOp::NodeScan {
                variable: "feed".into(),
                label: Some("Feed".into()),
                property_projection: None,
            },
            PlanOp::ExpandFilter {
                src: "feed".into(),
                edge: "e1".into(),
                dst: "p".into(),
                direction: gleaph_gql::types::EdgeDirection::PointingLeft,
                label: Some(EdgeLabelRef::new("IN_PUBLIC_FEED")),
                label_expr: None,
                var_len: None,
                indexed_edge_equality: None,
                edge_inline_property_predicate: None,
                edge_inline_vector_predicate: None,
                dst_filter: vec![Expr::new(ExprKind::IsLabeled {
                    expr: Box::new(Expr::new(ExprKind::Variable("p".into()))),
                    label: LabelExpr::Name("Post".into()),
                    negated: false,
                })],
                edge_property_projection: None,
                dst_property_projection: None,
                hop_aux_binding: None,
                emit_edge_binding: false,
                near_group_var: None,
                far_group_var: None,
                path_var: None,
                emit_path_binding: false,
            },
            PlanOp::ExpandFilter {
                src: "p".into(),
                edge: "e2".into(),
                dst: "author".into(),
                direction: gleaph_gql::types::EdgeDirection::PointingLeft,
                label: Some(EdgeLabelRef::new("POSTED")),
                label_expr: None,
                var_len: None,
                indexed_edge_equality: None,
                edge_inline_property_predicate: None,
                edge_inline_vector_predicate: None,
                dst_filter: vec![Expr::new(ExprKind::IsLabeled {
                    expr: Box::new(Expr::new(ExprKind::Variable("author".into()))),
                    label: LabelExpr::Name("User".into()),
                    negated: false,
                })],
                edge_property_projection: None,
                dst_property_projection: None,
                hop_aux_binding: None,
                emit_edge_binding: false,
                near_group_var: None,
                far_group_var: None,
                path_var: None,
                emit_path_binding: false,
            },
            PlanOp::Project {
                columns: vec![
                    crate::plan::ProjectColumn {
                        expr: Expr::new(ExprKind::PropertyAccess {
                            expr: Box::new(Expr::new(ExprKind::Variable("p".into()))),
                            property: "demo_id".into(),
                        }),
                        alias: Some("post_id".into()),
                    },
                    crate::plan::ProjectColumn {
                        expr: Expr::new(ExprKind::PropertyAccess {
                            expr: Box::new(Expr::new(ExprKind::Variable("author".into()))),
                            property: "name".into(),
                        }),
                        alias: Some("author_name".into()),
                    },
                ],
                distinct: false,
            },
        ];
        apply_node_property_projections(&mut ops);
        let PlanOp::ExpandFilter {
            dst_property_projection,
            ..
        } = &ops[1]
        else {
            panic!("expected first ExpandFilter");
        };
        assert!(
            dst_property_projection.is_none(),
            "dst 'p' must stay a full vertex because it is used as a later expand source, got {dst_property_projection:?}"
        );
    }

    #[test]
    fn downstream_expand_source_keeps_destination_vertex_full() {
        let mut ops = vec![
            PlanOp::NodeScan {
                variable: "a".into(),
                label: Some("Person".into()),
                property_projection: None,
            },
            PlanOp::Expand {
                src: "a".into(),
                edge: "e1".into(),
                dst: "b".into(),
                direction: EdgeDirection::PointingRight,
                label: Some("KNOWS".into()),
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
            PlanOp::Expand {
                src: "b".into(),
                edge: "e2".into(),
                dst: "c".into(),
                direction: EdgeDirection::PointingRight,
                label: Some("KNOWS".into()),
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
            PlanOp::Project {
                columns: vec![crate::plan::ProjectColumn {
                    expr: Expr::new(ExprKind::PropertyAccess {
                        expr: Box::new(Expr::new(ExprKind::Variable("c".into()))),
                        property: "name".into(),
                    }),
                    alias: Some("c_name".into()),
                }],
                distinct: false,
            },
        ];
        apply_node_property_projections(&mut ops);
        let PlanOp::Expand {
            dst_property_projection,
            ..
        } = &ops[1]
        else {
            panic!("expected first Expand");
        };
        assert!(
            dst_property_projection.is_none(),
            "dst 'b' must stay a full vertex because it is used as a later expand source"
        );
    }
}
