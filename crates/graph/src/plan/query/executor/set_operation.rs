//! §14.2 composite set operations (`UNION`, `EXCEPT`, `INTERSECT`, `OTHERWISE`).

use std::collections::{HashMap, HashSet};

use leaph_gql::ast::SetOp;
use leaph_gql_planner::plan::PhysicalPlan;

use super::super::error::PlanQueryError;
use super::super::row::PlanRow;
use super::context::ExecuteCtx;
use super::dedup_rows;
use super::ops::execute_ops_from;
use super::row_key::RowKey;

pub(crate) async fn execute_set_operation(
    ctx: &ExecuteCtx<'_>,
    left: Vec<PlanRow>,
    op: SetOp,
    right: &PhysicalPlan,
    right_input: Vec<PlanRow>,
) -> Result<Vec<PlanRow>, PlanQueryError> {
    if matches!(op, SetOp::Otherwise) {
        if left.is_empty() {
            return execute_ops_from(ctx, right.ops(), right_input).await;
        }
        return Ok(left);
    }
    let right_rows = execute_ops_from(ctx, right.ops(), right_input).await?;
    Ok(apply_set_op(op, left, right_rows))
}

fn apply_set_op(op: SetOp, left: Vec<PlanRow>, right: Vec<PlanRow>) -> Vec<PlanRow> {
    let mut out = left;
    match op {
        SetOp::UnionAll => out.extend(right),
        SetOp::Union | SetOp::UnionDistinct => {
            out.extend(right);
            dedup_rows(&mut out);
        }
        SetOp::Except | SetOp::ExceptDistinct => {
            let right: HashSet<RowKey> = right.iter().map(RowKey::from).collect();
            out.retain(|row| !right.contains(&RowKey::from(row)));
            dedup_rows(&mut out);
        }
        SetOp::Intersect | SetOp::IntersectDistinct => {
            // Each row of the right goes with one of the left, so a second one finds none.
            let mut right: HashSet<RowKey> = right.iter().map(RowKey::from).collect();
            out.retain(|row| right.remove(&RowKey::from(row)));
        }
        SetOp::ExceptAll => {
            let mut right = Counts::of(&right);
            out.retain(|row| !right.take(row));
        }
        SetOp::IntersectAll => {
            let mut right = Counts::of(&right);
            out.retain(|row| right.take(row));
        }
        SetOp::Otherwise => unreachable!("handled in execute_set_operation"),
    }
    out
}

/// How many rows of each kind there are.
struct Counts(HashMap<RowKey, usize>);

impl Counts {
    fn of(rows: &[PlanRow]) -> Self {
        let mut counts = HashMap::new();
        for row in rows {
            *counts.entry(RowKey::from(row)).or_default() += 1;
        }
        Self(counts)
    }

    /// Take away one row like `row`, and say whether there was one.
    fn take(&mut self, row: &PlanRow) -> bool {
        match self.0.get_mut(&RowKey::from(row)) {
            Some(left) if *left > 0 => {
                *left -= 1;
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use leaph_gql::Value;
    use leaph_gql::ast::{Expr, ExprKind};
    use leaph_gql_planner::plan::{PlanOp, ProjectColumn, Str};
    use leaph_gql_planner::{BindingLayout, PhysicalPlan};
    use std::sync::Arc;

    use super::super::PlanBinding;
    use super::super::test_support::params;
    use crate::facade::GraphStore;
    use crate::gql_execution_context::GqlExecutionContext;

    fn scalar_row(name: &str, value: i64) -> PlanRow {
        let mut row = PlanRow::new();
        row.introduce(name.to_owned(), PlanBinding::Value(Value::Int64(value)))
            .expect("fresh test binding");
        row
    }

    fn indexed_scalar_row(name: &str, value: i64) -> PlanRow {
        PlanRow::with_layout_and_binding(
            Arc::new(BindingLayout::single(name.into())),
            name,
            PlanBinding::Value(Value::Int64(value)),
        )
    }

    fn project_var_as_plan(variable: &str, alias: &str) -> PhysicalPlan {
        PhysicalPlan::from_ops(vec![PlanOp::Project {
            columns: vec![ProjectColumn {
                expr: Expr::new(ExprKind::Variable(variable.to_owned())),
                alias: Some(Str::from(alias)),
            }],
            distinct: false,
        }])
    }

    #[test]
    fn union_all_preserves_duplicates() {
        let left = vec![scalar_row("x", 1), scalar_row("x", 1)];
        let right = vec![scalar_row("x", 2)];
        let out = apply_set_op(SetOp::UnionAll, left, right);
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn union_distinct_dedups() {
        let left = vec![scalar_row("x", 1), scalar_row("x", 1)];
        let right = vec![scalar_row("x", 1)];
        let out = apply_set_op(SetOp::UnionDistinct, left, right);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn union_distinct_matches_rows_with_different_storage() {
        let left = vec![indexed_scalar_row("x", 1)];
        let right = vec![scalar_row("x", 1)];
        let out = apply_set_op(SetOp::UnionDistinct, left, right);
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn set_operations_go_by_the_rule_of_equality() {
        let float = |value: f64| {
            let mut row = PlanRow::new();
            row.introduce("x".to_owned(), PlanBinding::Value(Value::Float64(value)))
                .expect("fresh test binding");
            row
        };
        let count = |op| {
            let left = vec![scalar_row("x", 5), scalar_row("x", 6), float(5.0)];
            apply_set_op(op, left, vec![float(5.0)]).len()
        };
        assert_eq!(count(SetOp::Union), 2);
        assert_eq!(count(SetOp::Except), 1);
        assert_eq!(count(SetOp::ExceptAll), 2);
        assert_eq!(count(SetOp::Intersect), 1);
        assert_eq!(count(SetOp::IntersectAll), 1);
    }

    #[test]
    fn except_distinct_dedups_left_rows() {
        let left = vec![scalar_row("x", 1), scalar_row("x", 1), scalar_row("x", 2)];
        let right = Vec::new();
        let out = apply_set_op(SetOp::ExceptDistinct, left, right);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], scalar_row("x", 1));
        assert_eq!(out[1], scalar_row("x", 2));
    }

    #[test]
    fn except_all_multiset() {
        let left = vec![scalar_row("x", 1), scalar_row("x", 1), scalar_row("x", 2)];
        let right = vec![scalar_row("x", 1)];
        let out = apply_set_op(SetOp::ExceptAll, left, right);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], scalar_row("x", 1));
        assert_eq!(out[1], scalar_row("x", 2));
    }

    #[test]
    fn intersect_all_multiplicity() {
        let left = vec![scalar_row("x", 1), scalar_row("x", 1), scalar_row("x", 2)];
        let right = vec![scalar_row("x", 1), scalar_row("x", 2), scalar_row("x", 2)];
        let out = apply_set_op(SetOp::IntersectAll, left, right);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0], scalar_row("x", 1));
        assert_eq!(out[1], scalar_row("x", 2));
    }

    #[test]
    fn otherwise_non_empty_left_skips_right_branch() {
        let store = GraphStore::new();
        let parameters = params();
        let ctx = ExecuteCtx::new(&store, &parameters, None, GqlExecutionContext::default());
        let right = project_var_as_plan("missing", "x");
        let left = vec![scalar_row("x", 1)];
        let right_input = vec![PlanRow::new()];

        let out = pollster::block_on(execute_set_operation(
            &ctx,
            left.clone(),
            SetOp::Otherwise,
            &right,
            right_input,
        ))
        .expect("otherwise should not evaluate the right branch when left is non-empty");

        assert_eq!(out, left);
    }

    #[test]
    fn otherwise_empty_left_executes_right_with_input() {
        let store = GraphStore::new();
        let parameters = params();
        let ctx = ExecuteCtx::new(&store, &parameters, None, GqlExecutionContext::default());
        let right = project_var_as_plan("n", "x");
        let right_input = vec![scalar_row("n", 42)];

        let out = pollster::block_on(execute_set_operation(
            &ctx,
            Vec::new(),
            SetOp::Otherwise,
            &right,
            right_input,
        ))
        .expect("otherwise should execute the right branch when left is empty");

        assert_eq!(out.len(), 1);
        assert_eq!(out[0], scalar_row("x", 42));
    }

    #[test]
    fn set_operation_right_branch_reads_input_bindings() {
        let store = GraphStore::new();
        let parameters = params();
        let ctx = ExecuteCtx::new(&store, &parameters, None, GqlExecutionContext::default());
        let right = project_var_as_plan("n", "x");
        let left = vec![scalar_row("x", 1)];
        let right_input = vec![scalar_row("n", 1)];

        let out = pollster::block_on(execute_set_operation(
            &ctx,
            left,
            SetOp::Union,
            &right,
            right_input,
        ))
        .expect("set operation should read the right branch input row");

        assert_eq!(out.len(), 1);
        assert_eq!(out[0], scalar_row("x", 1));
    }
}
