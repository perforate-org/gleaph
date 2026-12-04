//! Constraint-based type checking (Phase B).
//!
//! Instead of emitting warnings inline during expression traversal, this module
//! collects **typed constraints** from the AST, assigns type variables to
//! sub-expressions, and solves them in a separate pass. This decouples inference
//! from validation and enables future cross-expression type propagation.

use crate::ast::*;
use crate::token::Span;
use crate::types::LabelExpr;
use std::collections::BTreeMap;

use super::env::{TypeEnv, WarningKind};
use super::infer::infer_expr;
use super::types::*;

/// Which schema table an inline pattern property belongs to.
#[derive(Clone, Copy)]
enum PatternElementKind {
    Node,
    Edge,
}

// ── Type variable / constraint definitions ──

/// Opaque identifier for a type variable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TypeVarId(pub usize);

/// A typed constraint extracted from the AST.
#[derive(Clone, Debug)]
pub enum TypedConstraint {
    /// Operands of an arithmetic operator must be compatible.
    Arithmetic {
        op: BinaryOp,
        left: TypeVarId,
        right: TypeVarId,
        span: Span,
    },
    /// Operands of a comparison must be comparable.
    Comparison {
        left: TypeVarId,
        right: TypeVarId,
        span: Span,
    },
    /// Expression must be boolean (WHERE / FILTER / HAVING context).
    MustBeBoolean { expr: TypeVarId, span: Span },
    /// IS NULL / IS NOT NULL on an expression.
    NullTest {
        expr: TypeVarId,
        negated: bool,
        span: Span,
    },
    /// Function call argument type constraint.
    FunctionCall {
        name: String,
        args: Vec<TypeVarId>,
        span: Span,
    },
}

/// The solved type table maps type variables to their inferred types.
#[derive(Debug)]
pub struct ConstraintSet {
    /// Type assigned to each type variable, indexed by `TypeVarId.0`.
    types: Vec<Type>,
    /// Accumulated constraints.
    constraints: Vec<TypedConstraint>,
    parameter_types: BTreeMap<String, Type>,
}

impl Default for ConstraintSet {
    fn default() -> Self {
        Self::new()
    }
}

impl ConstraintSet {
    #[must_use]
    pub fn new() -> Self {
        Self {
            types: Vec::new(),
            constraints: Vec::new(),
            parameter_types: BTreeMap::new(),
        }
    }

    /// Allocate a new type variable with the given inferred type.
    pub fn alloc(&mut self, ty: Type) -> TypeVarId {
        let id = TypeVarId(self.types.len());
        self.types.push(ty);
        id
    }

    /// Get the resolved type for a type variable.
    #[must_use]
    pub fn get(&self, id: TypeVarId) -> &Type {
        &self.types[id.0]
    }

    /// Add a constraint.
    pub fn add(&mut self, constraint: TypedConstraint) {
        self.constraints.push(constraint);
    }

    /// Types inferred for value parameters from schema-aware expression constraints.
    #[must_use]
    pub fn parameter_types(&self) -> &BTreeMap<String, Type> {
        &self.parameter_types
    }

    fn record_parameter_constraint(&mut self, env: &TypeEnv<'_>, left: &Expr, right: &Expr) {
        let Some((name, other)) =
            parameter_and_other(left, right).or_else(|| parameter_and_other(right, left))
        else {
            return;
        };
        let ty = infer_expr(env, other);
        if is_unknown(&ty) || is_null(&ty) || is_never(&ty) {
            return;
        }
        self.merge_parameter_type(name, ty);
    }

    /// Record one parameter type, widening to a union when a second constraint disagrees.
    fn merge_parameter_type(&mut self, name: &str, ty: Type) {
        self.parameter_types
            .entry(name.to_owned())
            .and_modify(|existing| {
                if existing != &ty {
                    let mut types = flatten_union(existing)
                        .into_iter()
                        .cloned()
                        .collect::<Vec<_>>();
                    types.extend(flatten_union(&ty).into_iter().cloned());
                    *existing = Type::Union(types);
                }
            })
            .or_insert(ty);
    }

    /// Collect constraints from a composite query expression.
    pub(crate) fn collect_from_composite_query(
        &mut self,
        env: &TypeEnv<'_>,
        cq: &CompositeQueryExpr,
    ) {
        self.collect_from_linear_query(env, &cq.left);
        for (_, lq) in &cq.rest {
            self.collect_from_linear_query(env, lq);
        }
    }

    fn collect_from_linear_query(&mut self, env: &TypeEnv<'_>, lq: &LinearQueryStatement) {
        for part in &lq.parts {
            self.collect_from_simple_query(env, part);
        }
        if let Some(ref result) = lq.result {
            self.collect_from_result(env, result);
        }
    }

    fn collect_from_simple_query(&mut self, env: &TypeEnv<'_>, sq: &SimpleQueryStatement) {
        match sq {
            SimpleQueryStatement::Match(m) => {
                self.collect_from_graph_pattern(env, &m.pattern);
                if let Some(ref where_expr) = m.pattern.where_clause {
                    self.collect_from_expr_constraints(env, where_expr);
                    let id = self.alloc(infer_expr(env, where_expr));
                    self.add(TypedConstraint::MustBeBoolean {
                        expr: id,
                        span: where_expr.span,
                    });
                }
            }
            SimpleQueryStatement::Filter(f) => {
                self.collect_from_expr_constraints(env, &f.condition);
                let id = self.alloc(infer_expr(env, &f.condition));
                self.add(TypedConstraint::MustBeBoolean {
                    expr: id,
                    span: f.condition.span,
                });
            }
            SimpleQueryStatement::Let(l) => {
                for binding in &l.bindings {
                    self.collect_from_expr_constraints(env, &binding.value);
                }
            }
            SimpleQueryStatement::For(f) => {
                self.collect_from_expr_constraints(env, &f.list);
            }
            #[cfg(feature = "gleaph")]
            SimpleQueryStatement::Search(s) => {
                self.collect_from_expr_constraints(env, s.provider.query());
                self.collect_from_expr_constraints(env, s.provider.limit());
                if let Some(filter) = s.provider.filter() {
                    self.collect_from_expr_constraints(env, filter);
                    let id = self.alloc(infer_expr(env, filter));
                    self.add(TypedConstraint::MustBeBoolean {
                        expr: id,
                        span: filter.span,
                    });
                }
            }
            SimpleQueryStatement::InlineProcedureCall(ipc) => {
                self.collect_from_composite_query(env, &ipc.body);
            }
            _ => {}
        }
    }

    /// Walk a graph pattern for constraints an expression-only walk misses: inline property
    /// values and element-level `WHERE` clauses.
    fn collect_from_graph_pattern(&mut self, env: &TypeEnv<'_>, pattern: &GraphPattern) {
        for path in &pattern.paths {
            self.collect_from_path_pattern(env, path);
        }
    }

    fn collect_from_path_pattern(&mut self, env: &TypeEnv<'_>, path: &PathPattern) {
        self.collect_from_path_expr(env, &path.expr);
        for extension in &path.extensions {
            self.collect_from_expr_constraints(env, &extension.expr);
        }
    }

    fn collect_from_path_expr(&mut self, env: &TypeEnv<'_>, expr: &PathPatternExpr) {
        match expr {
            PathPatternExpr::Term(term) => self.collect_from_path_term(env, term),
            PathPatternExpr::MultisetAlternation(terms) | PathPatternExpr::PatternUnion(terms) => {
                for term in terms {
                    self.collect_from_path_term(env, term);
                }
            }
        }
    }

    fn collect_from_path_term(&mut self, env: &TypeEnv<'_>, term: &PathTerm) {
        for factor in &term.factors {
            self.collect_from_path_primary(env, &factor.primary);
        }
    }

    fn collect_from_path_primary(&mut self, env: &TypeEnv<'_>, primary: &PathPrimary) {
        match primary {
            PathPrimary::Node(node) => {
                self.collect_from_inline_properties(
                    env,
                    node.label.as_ref(),
                    &node.properties,
                    PatternElementKind::Node,
                );
                if let Some(clause) = node.where_clause.as_deref() {
                    self.collect_from_element_where(env, clause);
                }
            }
            PathPrimary::Edge(edge) => {
                self.collect_from_inline_properties(
                    env,
                    edge.label.as_ref(),
                    &edge.properties,
                    PatternElementKind::Edge,
                );
                if let Some(clause) = edge.where_clause.as_deref() {
                    self.collect_from_element_where(env, clause);
                }
            }
            PathPrimary::Parenthesized {
                expr, where_clause, ..
            } => {
                self.collect_from_path_expr(env, expr);
                if let Some(clause) = where_clause.as_deref() {
                    self.collect_from_element_where(env, clause);
                }
            }
            // A simplified path carries labels only: no property maps and no `WHERE` clause, so it
            // contributes no parameter constraints.
            PathPrimary::Simplified(_) => {}
        }
    }

    fn collect_from_element_where(&mut self, env: &TypeEnv<'_>, clause: &Expr) {
        self.collect_from_expr_constraints(env, clause);
        let id = self.alloc(infer_expr(env, clause));
        self.add(TypedConstraint::MustBeBoolean {
            expr: id,
            span: clause.span,
        });
    }

    /// Collect constraints from inline pattern property values.
    ///
    /// `MATCH (g:Genre {name: $genre})` binds `$genre` to the declared property type exactly like
    /// `WHERE g.name = $genre` does. Before this walk, an inline property was the one place a
    /// parameter could appear without entering `parameter_types`, so the prepared manifest omitted
    /// those parameters and routing could never extract the slot.
    fn collect_from_inline_properties(
        &mut self,
        env: &TypeEnv<'_>,
        label: Option<&LabelExpr>,
        properties: &[PropertySetting],
        element: PatternElementKind,
    ) {
        if properties.is_empty() {
            return;
        }
        let label_names = super::pattern::extract_label_names(label);
        let declared = match element {
            PatternElementKind::Node => env.schema.node_property_types(&label_names),
            PatternElementKind::Edge => label_names
                .first()
                .map(|name| env.schema.edge_property_types(name))
                .unwrap_or_default(),
        };
        for setting in properties {
            self.collect_from_expr_constraints(env, &setting.value);
            let Some(name) = parameter_name(&setting.value) else {
                continue;
            };
            let Some((_, declared_type, not_null)) = declared
                .iter()
                .find(|(property, _, _)| property == &setting.name)
            else {
                continue;
            };
            let mut ty = Type::from_value_type(declared_type);
            if *not_null && !matches!(ty, Type::NonNull(_)) {
                ty = Type::NonNull(Box::new(ty));
            }
            self.merge_parameter_type(name, ty);
        }
    }

    fn collect_from_result(&mut self, env: &TypeEnv<'_>, result: &ResultStatement) {
        match result {
            ResultStatement::Return(ret) => {
                if let ReturnBody::Items { items, having, .. } = &ret.body {
                    for item in items {
                        self.collect_from_expr_constraints(env, &item.expr);
                    }
                    if let Some(h) = having {
                        let id = self.alloc(infer_expr(env, h));
                        self.add(TypedConstraint::MustBeBoolean {
                            expr: id,
                            span: h.span,
                        });
                    }
                }
            }
            ResultStatement::Select(sel) => {
                if let SelectBody::Items { items, having, .. } = &sel.body {
                    for item in items {
                        self.collect_from_expr_constraints(env, &item.expr);
                    }
                    if let Some(h) = having {
                        let id = self.alloc(infer_expr(env, h));
                        self.add(TypedConstraint::MustBeBoolean {
                            expr: id,
                            span: h.span,
                        });
                    }
                }
            }
            ResultStatement::Finish => {}
        }
    }

    /// Recursively collect constraints from an expression tree.
    fn collect_from_expr_constraints(&mut self, env: &TypeEnv<'_>, expr: &Expr) {
        match &expr.kind {
            ExprKind::BinaryOp { op, left, right } => {
                self.collect_from_expr_constraints(env, left);
                self.collect_from_expr_constraints(env, right);
                let lt = self.alloc(infer_expr(env, left));
                let rt = self.alloc(infer_expr(env, right));
                self.add(TypedConstraint::Arithmetic {
                    op: *op,
                    left: lt,
                    right: rt,
                    span: left.span,
                });
            }
            ExprKind::Compare { left, right, .. } => {
                self.collect_from_expr_constraints(env, left);
                self.collect_from_expr_constraints(env, right);
                self.record_parameter_constraint(env, left, right);
                let lt = self.alloc(infer_expr(env, left));
                let rt = self.alloc(infer_expr(env, right));
                self.add(TypedConstraint::Comparison {
                    left: lt,
                    right: rt,
                    span: left.span,
                });
            }
            ExprKind::IsNull(inner) => {
                self.collect_from_expr_constraints(env, inner);
                let id = self.alloc(infer_expr(env, inner));
                self.add(TypedConstraint::NullTest {
                    expr: id,
                    negated: false,
                    span: inner.span,
                });
            }
            ExprKind::IsNotNull(inner) => {
                self.collect_from_expr_constraints(env, inner);
                let id = self.alloc(infer_expr(env, inner));
                self.add(TypedConstraint::NullTest {
                    expr: id,
                    negated: true,
                    span: inner.span,
                });
            }
            ExprKind::FunctionCall { name, args, .. } => {
                for arg in args {
                    self.collect_from_expr_constraints(env, arg);
                }
                let arg_ids: Vec<TypeVarId> = args
                    .iter()
                    .map(|a| self.alloc(infer_expr(env, a)))
                    .collect();
                let fn_name = name.parts.first().cloned().unwrap_or_default();
                self.add(TypedConstraint::FunctionCall {
                    name: fn_name,
                    args: arg_ids,
                    span: expr.span,
                });
            }
            ExprKind::Aggregate {
                expr: arg,
                expr2,
                filter,
                ..
            } => {
                if let Some(e) = arg {
                    self.collect_from_expr_constraints(env, e);
                }
                if let Some(e) = expr2 {
                    self.collect_from_expr_constraints(env, e);
                }
                if let Some(f) = filter {
                    let id = self.alloc(infer_expr(env, f));
                    self.add(TypedConstraint::MustBeBoolean {
                        expr: id,
                        span: f.span,
                    });
                }
            }
            ExprKind::And(l, r) | ExprKind::Or(l, r) | ExprKind::Xor(l, r) => {
                self.collect_from_expr_constraints(env, l);
                self.collect_from_expr_constraints(env, r);
            }
            ExprKind::Not(inner) => self.collect_from_expr_constraints(env, inner),
            ExprKind::CaseSimple {
                operand,
                when_clauses,
                else_clause,
            } => {
                self.collect_from_expr_constraints(env, operand);
                for wc in when_clauses {
                    self.collect_from_expr_constraints(env, &wc.condition);
                    self.collect_from_expr_constraints(env, &wc.result);
                }
                if let Some(e) = else_clause {
                    self.collect_from_expr_constraints(env, e);
                }
            }
            ExprKind::CaseSearched {
                when_clauses,
                else_clause,
            } => {
                for wc in when_clauses {
                    let id = self.alloc(infer_expr(env, &wc.condition));
                    self.add(TypedConstraint::MustBeBoolean {
                        expr: id,
                        span: wc.condition.span,
                    });
                    self.collect_from_expr_constraints(env, &wc.result);
                }
                if let Some(e) = else_clause {
                    self.collect_from_expr_constraints(env, e);
                }
            }
            ExprKind::Coalesce(exprs) => {
                for e in exprs {
                    self.collect_from_expr_constraints(env, e);
                }
            }
            ExprKind::UnaryOp { expr: inner, .. } => {
                self.collect_from_expr_constraints(env, inner);
                // UnaryOp type checking handled in Phase A.
            }
            ExprKind::StringPredicate {
                expr: target,
                pattern,
                escape,
                ..
            } => {
                self.collect_from_expr_constraints(env, target);
                self.collect_from_expr_constraints(env, pattern);
                self.record_parameter_constraint(env, target, pattern);
                self.record_parameter_constraint(env, pattern, target);
                if let Some(escape) = escape {
                    self.collect_from_expr_constraints(env, escape);
                    self.record_parameter_constraint(env, escape, target);
                }
            }
            ExprKind::Concat(l, r) | ExprKind::NullIf(l, r) => {
                self.collect_from_expr_constraints(env, l);
                self.collect_from_expr_constraints(env, r);
            }
            ExprKind::Cast { expr: inner, .. }
            | ExprKind::PropertyAccess { expr: inner, .. }
            | ExprKind::Paren(inner)
            | ExprKind::IsLabeled { expr: inner, .. }
            | ExprKind::IsTyped { expr: inner, .. }
            | ExprKind::IsDirected { expr: inner, .. }
            | ExprKind::IsNormalized { expr: inner, .. }
            | ExprKind::PropertyExists { expr: inner, .. }
            | ExprKind::IsTruth { expr: inner, .. } => {
                self.collect_from_expr_constraints(env, inner);
            }
            ExprKind::IsSourceOf { node, edge, .. } | ExprKind::IsDestOf { node, edge, .. } => {
                self.collect_from_expr_constraints(env, node);
                self.collect_from_expr_constraints(env, edge);
            }
            ExprKind::ListLiteral(elems) | ExprKind::ListConstructor { items: elems, .. } => {
                for e in elems {
                    self.collect_from_expr_constraints(env, e);
                }
            }
            ExprKind::RecordLiteral(fields) | ExprKind::RecordConstructor(fields) => {
                for (_, v) in fields {
                    self.collect_from_expr_constraints(env, v);
                }
            }
            ExprKind::LetIn {
                bindings,
                expr: body,
            } => {
                for b in bindings {
                    self.collect_from_expr_constraints(env, &b.value);
                }
                self.collect_from_expr_constraints(env, body);
            }
            ExprKind::AllDifferent(exprs) | ExprKind::Same(exprs) => {
                for e in exprs {
                    self.collect_from_expr_constraints(env, e);
                }
            }
            ExprKind::ExistsSubquery(cq) | ExprKind::ValueSubquery(cq) => {
                self.collect_from_composite_query(env, cq);
            }
            _ => {
                // Leaf nodes: Literal, Variable, Parameter, etc.
            }
        }
    }

    /// Solve all collected constraints and emit warnings into `env`.
    pub(crate) fn solve(&self, env: &mut TypeEnv<'_>) {
        for (idx, constraint) in self.constraints.iter().enumerate() {
            match constraint {
                TypedConstraint::Arithmetic {
                    op,
                    left,
                    right,
                    span,
                } => {
                    let lt = self.get(*left);
                    let rt = self.get(*right);
                    if is_unknown(lt)
                        || is_unknown(rt)
                        || is_null(lt)
                        || is_null(rt)
                        || is_never(lt)
                        || is_never(rt)
                    {
                        continue;
                    }
                    let lefts = flatten_union(lt);
                    let rights = flatten_union(rt);
                    let ok = match op {
                        BinaryOp::Add => lefts
                            .iter()
                            .any(|l| rights.iter().any(|r| types_addable(l, r))),
                        BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div => lefts.iter().any(|l| {
                            rights
                                .iter()
                                .any(|r| types_arithmetic(l, r, *op == BinaryOp::Sub))
                        }),
                    };
                    if !ok {
                        env.warn_at_with_provenance(
                            WarningKind::BinaryOpMismatch,
                            format!(
                                "[phase-b] operator {op} applied to incompatible types: {lt:?} and {rt:?}"
                            ),
                            *span,
                            super::env::WarningProvenance::Constraint(idx),
                        );
                    }
                }
                TypedConstraint::Comparison { left, right, span } => {
                    let lt = self.get(*left);
                    let rt = self.get(*right);
                    if is_unknown(lt)
                        || is_unknown(rt)
                        || is_null(lt)
                        || is_null(rt)
                        || is_never(lt)
                        || is_never(rt)
                    {
                        continue;
                    }
                    let lefts = flatten_union(lt);
                    let rights = flatten_union(rt);
                    if !lefts
                        .iter()
                        .any(|l| rights.iter().any(|r| types_comparable(l, r)))
                    {
                        env.warn_at_with_provenance(
                            WarningKind::ComparisonMismatch,
                            format!(
                                "[phase-b] comparison between incompatible types: {lt:?} and {rt:?}"
                            ),
                            *span,
                            super::env::WarningProvenance::Constraint(idx),
                        );
                    }
                }
                TypedConstraint::MustBeBoolean { expr, span } => {
                    let ty = self.get(*expr);
                    let unwrapped = unwrap_nonnull(ty);
                    if is_never(unwrapped) || is_unknown(unwrapped) || is_null(unwrapped) {
                        continue;
                    }
                    match unwrapped {
                        Type::Scalar(ValueType::Bool { .. }) => {}
                        Type::Scalar(vt) => {
                            env.warn_at_with_provenance(
                                WarningKind::NonBooleanCondition,
                                format!("[phase-b] condition has type {vt:?}, expected Bool"),
                                *span,
                                super::env::WarningProvenance::Constraint(idx),
                            );
                        }
                        _ => {}
                    }
                }
                TypedConstraint::NullTest {
                    expr,
                    negated,
                    span,
                } => {
                    let ty = self.get(*expr);
                    if matches!(ty, Type::NonNull(_)) {
                        env.warn_at_with_provenance(
                            WarningKind::NullCheckOnNonNull,
                            if *negated {
                                "[phase-b] IS NOT NULL on a NOT NULL property (always true)".into()
                            } else {
                                "[phase-b] IS NULL on a NOT NULL property (always false)".into()
                            },
                            *span,
                            super::env::WarningProvenance::Constraint(idx),
                        );
                    }
                }
                #[cfg_attr(
                    not(feature = "cypher"),
                    expect(unused_variables, reason = "only the Cypher checks read the call")
                )]
                TypedConstraint::FunctionCall { name, args, span } => {
                    // GQL standard: no argument-type constraints for generic FunctionCall.
                    // Cypher-only checks below.
                    #[cfg(feature = "cypher")]
                    {
                        let lower = name.to_ascii_lowercase();
                        match lower.as_str() {
                            "id" | "labels" if args.len() == 1 => {
                                let ty = self.get(args[0]);
                                if !is_unknown(ty) && !matches!(ty, Type::Node(_)) {
                                    env.warn_at_with_provenance(
                                        WarningKind::FunctionArgMismatch,
                                        format!(
                                            "[phase-b] {lower}() expects a node argument, got {ty:?}"
                                        ),
                                        *span,
                                        super::env::WarningProvenance::Constraint(idx),
                                    );
                                }
                            }
                            "type" if args.len() == 1 => {
                                let ty = self.get(args[0]);
                                if !is_unknown(ty) && !matches!(ty, Type::Edge(_)) {
                                    env.warn_at_with_provenance(
                                        WarningKind::FunctionArgMismatch,
                                        format!(
                                            "[phase-b] type() expects an edge argument, got {ty:?}"
                                        ),
                                        *span,
                                        super::env::WarningProvenance::Constraint(idx),
                                    );
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }
}

/// The canonical parameter name of an expression (`$x` and `($x)` both answer `x`).
fn parameter_name(expr: &Expr) -> Option<&str> {
    match &expr.kind {
        ExprKind::Parameter(name) => Some(name.trim_start_matches('$')),
        ExprKind::Paren(inner) => parameter_name(inner),
        _ => None,
    }
}

fn parameter_and_other<'a>(parameter: &'a Expr, other: &'a Expr) -> Option<(&'a str, &'a Expr)> {
    parameter_name(parameter).map(|name| (name, other))
}
