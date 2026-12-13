//! The name a projected column answers under: the Graph names its result columns by it, and the
//! Router finds the columns of shards' rows by it (ADR 0169).

use leaph_gql::ast::{Expr, ExprKind};
use leaph_gql_planner::plan::ProjectColumn;

/// The column's alias, or else the name of its expression.
#[must_use]
pub fn project_column_name(column: &ProjectColumn) -> String {
    column
        .alias
        .as_ref()
        .map_or_else(|| expression_name(&column.expr), ToString::to_string)
}

/// The name an unaliased column takes from its expression: a variable's name, `v.p` for a
/// property, `expr` for anything else.
#[must_use]
pub fn expression_name(expr: &Expr) -> String {
    match &expr.kind {
        ExprKind::Variable(name) => name.clone(),
        ExprKind::PropertyAccess { expr, property } => {
            format!("{}.{property}", expression_name(expr))
        }
        _ => "expr".to_owned(),
    }
}
