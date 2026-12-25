//! The name a projected column answers under: the Graph names its result columns by it, and the
//! Router finds the columns of shards' rows by it (ADR 0169).

use leaph_gql_planner::plan::ProjectColumn;

/// The column's alias, or else the name of its expression.
#[must_use]
pub fn project_column_name(column: &ProjectColumn) -> String {
    column
        .alias
        .as_ref()
        .map_or_else(|| column.expr.column_name(), ToString::to_string)
}
