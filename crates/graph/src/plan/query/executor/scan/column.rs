//! A node scan narrowed by the property filter after it, through an integer vertex column.

use std::collections::BTreeMap;

use gleaph_graph_kernel::entry::VertexId;
use leaph_gql::Value;
use leaph_gql::ast::{CmpOp, Expr, ExprKind, UnaryOp};

use crate::facade::GraphStore;
use crate::facade::{ColumnRange, Comparison};
use crate::gql_execution_context::GqlExecutionContext;
use crate::plan::query::error::PlanQueryError;

/// The vertices a scan of `variable` followed by a filter of `predicates` need look at, when a
/// predicate compares a property of `variable` that has an integer vertex column with an
/// integer: a superset of the vertices that pass those predicates, ascending. `None` when no
/// predicate narrows the scan.
pub(crate) fn column_candidates(
    store: &GraphStore,
    variable: &str,
    predicates: &[Expr],
    parameters: &BTreeMap<String, Value>,
    execution: &GqlExecutionContext,
) -> Result<Option<Vec<VertexId>>, PlanQueryError> {
    let mut range: Option<ColumnRange> = None;
    for predicate in predicates {
        let Some((property, comparison, n)) = integer_comparison(variable, predicate, parameters)
        else {
            continue;
        };
        let Some(property) = execution.resolved_property_id(property) else {
            continue;
        };
        match &mut range {
            Some(range) if range.property() == property => {
                range.narrow(comparison, n);
            }
            Some(_) => {}
            None => {
                if let Some(mut whole) = store.vertex_column_range(property)
                    && whole.narrow(comparison, n)
                {
                    range = Some(whole);
                }
            }
        }
    }
    range
        .map(|range| store.vertex_column_candidates(&range))
        .transpose()
        .map_err(PlanQueryError::from)
}

/// `predicate` as `variable.property` compared with an integer literal or parameter: the
/// property's name, how its value compares, and the integer.
fn integer_comparison<'a>(
    variable: &str,
    predicate: &'a Expr,
    parameters: &BTreeMap<String, Value>,
) -> Option<(&'a str, Comparison, i128)> {
    let ExprKind::Compare { left, op, right } = &predicate.kind else {
        return None;
    };
    let (property, op, other) = match (property_of(variable, left), property_of(variable, right)) {
        (Some(property), None) => (property, *op, right),
        (None, Some(property)) => (property, flipped(*op), left),
        _ => return None,
    };
    let comparison = match op {
        CmpOp::Eq => Comparison::Equal,
        CmpOp::Lt => Comparison::Below,
        CmpOp::Le => Comparison::AtMost,
        CmpOp::Gt => Comparison::Above,
        CmpOp::Ge => Comparison::AtLeast,
        CmpOp::Ne => return None,
    };
    Some((property, comparison, constant_integer(other, parameters)?))
}

/// `expr` as an integer, when it is an integer literal or parameter, maybe signed.
fn constant_integer(expr: &Expr, parameters: &BTreeMap<String, Value>) -> Option<i128> {
    match &expr.kind {
        ExprKind::Literal(value) => integer(value),
        ExprKind::Parameter(name) => {
            integer(parameters.get(crate::plan::query::param_map_key(name))?)
        }
        ExprKind::UnaryOp { op, expr } => {
            let n = constant_integer(expr, parameters)?;
            match op {
                UnaryOp::Neg => n.checked_neg(),
                UnaryOp::Pos => Some(n),
            }
        }
        _ => None,
    }
}

/// The property `expr` reads of `variable`, if it is `variable.property`.
fn property_of<'a>(variable: &str, expr: &'a Expr) -> Option<&'a str> {
    match &expr.kind {
        ExprKind::PropertyAccess { expr, property } => {
            matches!(&expr.kind, ExprKind::Variable(name) if name == variable)
                .then_some(property.as_str())
        }
        _ => None,
    }
}

/// `a op b` as `b op' a`.
const fn flipped(op: CmpOp) -> CmpOp {
    match op {
        CmpOp::Lt => CmpOp::Gt,
        CmpOp::Le => CmpOp::Ge,
        CmpOp::Gt => CmpOp::Lt,
        CmpOp::Ge => CmpOp::Le,
        CmpOp::Eq => CmpOp::Eq,
        CmpOp::Ne => CmpOp::Ne,
    }
}

/// `value` as an integer, if it is one that fits an `i128`.
fn integer(value: &Value) -> Option<i128> {
    match value {
        Value::Int8(n) => Some(i128::from(*n)),
        Value::Int16(n) => Some(i128::from(*n)),
        Value::Int32(n) => Some(i128::from(*n)),
        Value::Int64(n) => Some(i128::from(*n)),
        Value::Int128(n) => Some(*n),
        Value::Uint8(n) => Some(i128::from(*n)),
        Value::Uint16(n) => Some(i128::from(*n)),
        Value::Uint32(n) => Some(i128::from(*n)),
        Value::Uint64(n) => Some(i128::from(*n)),
        Value::Uint128(n) => i128::try_from(*n).ok(),
        _ => None,
    }
}
