//! Post-merge `HAVING` evaluation on federated aggregate rows.
//!
//! Shard-local `PlanOp::Filter` between `Aggregate` and `Project` is stripped for multi-shard
//! dispatch; the Router's finish filters merged rows here (ADR 0169).

use std::collections::BTreeMap;

use leaph_gql::Value;
use leaph_gql::ast::{BinaryOp, CmpOp, Expr, ExprKind};
use leaph_gql::value::cmp::compare_values;

/// The column of a merged row that holds each aggregate a `HAVING` reads.
type AggregateColumns = [(Expr, String)];

/// Evaluate whether a merged value row satisfies a post-aggregate `HAVING` predicate.
pub fn row_passes_having(
    row: &BTreeMap<String, Value>,
    condition: &Expr,
    spec: &AggregateColumns,
    params: &BTreeMap<String, Value>,
) -> Result<bool, String> {
    let value = eval_having_expr(row, condition, spec, params)?;
    Ok(truthy(value)? == Some(true))
}

fn eval_having_expr(
    row: &BTreeMap<String, Value>,
    expr: &Expr,
    spec: &AggregateColumns,
    params: &BTreeMap<String, Value>,
) -> Result<Value, String> {
    match &expr.kind {
        ExprKind::Paren(inner) => eval_having_expr(row, inner, spec, params),
        ExprKind::Literal(value) => Ok(value.clone()),
        ExprKind::Parameter(name) => params
            .get(name)
            .cloned()
            .ok_or_else(|| format!("missing query parameter `{name}`")),
        ExprKind::Variable(name) => row
            .get(name)
            .cloned()
            .ok_or_else(|| format!("missing HAVING column `{name}`")),
        ExprKind::Aggregate { .. } => resolve_aggregate_column(row, expr, spec),
        ExprKind::Compare { left, op, right } => {
            let left = eval_having_expr(row, left, spec, params)?;
            let right = eval_having_expr(row, right, spec, params)?;
            eval_compare(left, *op, right)
        }
        ExprKind::And(left, right) => {
            let left = eval_having_expr(row, left, spec, params)?;
            let right = eval_having_expr(row, right, spec, params)?;
            eval_and(left, right)
        }
        ExprKind::Or(left, right) => {
            let left = eval_having_expr(row, left, spec, params)?;
            let right = eval_having_expr(row, right, spec, params)?;
            eval_or(left, right)
        }
        ExprKind::Not(inner) => eval_not(eval_having_expr(row, inner, spec, params)?),
        ExprKind::IsNull(inner) => {
            let value = eval_having_expr(row, inner, spec, params)?;
            Ok(Value::Bool(value == Value::Null))
        }
        ExprKind::IsNotNull(inner) => {
            let value = eval_having_expr(row, inner, spec, params)?;
            Ok(Value::Bool(value != Value::Null))
        }
        ExprKind::BinaryOp { left, op, right } if matches!(op, BinaryOp::Add | BinaryOp::Sub) => {
            let left = eval_having_expr(row, left, spec, params)?;
            let right = eval_having_expr(row, right, spec, params)?;
            eval_numeric_binary(*op, left, right)
        }
        other => Err(format!("unsupported HAVING expression: {other:?}")),
    }
}

fn resolve_aggregate_column(
    row: &BTreeMap<String, Value>,
    expr: &Expr,
    spec: &AggregateColumns,
) -> Result<Value, String> {
    let (_, column) = spec
        .iter()
        .find(|(aggregate, _)| aggregate == expr)
        .ok_or_else(|| format!("no merged column for aggregate {expr:?}"))?;
    row.get(column)
        .cloned()
        .ok_or_else(|| format!("missing merged aggregate column `{column}`"))
}

fn truthy(value: Value) -> Result<Option<bool>, String> {
    match value {
        Value::Bool(value) => Ok(Some(value)),
        Value::Null => Ok(None),
        _ => Err(format!("expected boolean HAVING result, got {value:?}")),
    }
}

fn eval_not(value: Value) -> Result<Value, String> {
    match value {
        Value::Bool(value) => Ok(Value::Bool(!value)),
        Value::Null => Ok(Value::Null),
        other => Err(format!("expected boolean for NOT, got {other:?}")),
    }
}

fn eval_and(left: Value, right: Value) -> Result<Value, String> {
    match (truthy(left)?, truthy(right)?) {
        (Some(false), _) | (_, Some(false)) => Ok(Value::Bool(false)),
        (None, _) | (_, None) => Ok(Value::Null),
        (Some(true), Some(true)) => Ok(Value::Bool(true)),
    }
}

fn eval_or(left: Value, right: Value) -> Result<Value, String> {
    match (truthy(left)?, truthy(right)?) {
        (Some(true), _) | (_, Some(true)) => Ok(Value::Bool(true)),
        (None, _) | (_, None) => Ok(Value::Null),
        (Some(false), Some(false)) => Ok(Value::Bool(false)),
    }
}

fn eval_compare(left: Value, op: CmpOp, right: Value) -> Result<Value, String> {
    if left == Value::Null || right == Value::Null {
        return Ok(Value::Null);
    }
    let Some(ordering) = compare_values(&left, &right) else {
        return Err(format!("incomparable HAVING values: {left:?} vs {right:?}"));
    };
    let matched = match op {
        CmpOp::Eq => ordering == std::cmp::Ordering::Equal,
        CmpOp::Ne => ordering != std::cmp::Ordering::Equal,
        CmpOp::Lt => ordering == std::cmp::Ordering::Less,
        CmpOp::Le => ordering != std::cmp::Ordering::Greater,
        CmpOp::Gt => ordering == std::cmp::Ordering::Greater,
        CmpOp::Ge => ordering != std::cmp::Ordering::Less,
    };
    Ok(Value::Bool(matched))
}

fn eval_numeric_binary(op: BinaryOp, left: Value, right: Value) -> Result<Value, String> {
    if left == Value::Null || right == Value::Null {
        return Ok(Value::Null);
    }
    let left = left
        .as_f64()
        .ok_or_else(|| format!("expected numeric HAVING operand, got {left:?}"))?;
    let right = right
        .as_f64()
        .ok_or_else(|| format!("expected numeric HAVING operand, got {right:?}"))?;
    let out = match op {
        BinaryOp::Add => left + right,
        BinaryOp::Sub => left - right,
        other => return Err(format!("unsupported numeric HAVING op: {other:?}")),
    };
    Ok(if out.fract() == 0.0 {
        Value::Int64(out as i64)
    } else {
        Value::Float64(out)
    })
}

#[cfg(test)]
mod tests {
    use leaph_gql::ast::{AggregateFunc, Expr, ExprKind};

    use super::*;

    fn count_star_gt(n: i64) -> Expr {
        Expr::new(ExprKind::Compare {
            left: Box::new(count_star()),
            op: CmpOp::Gt,
            right: Box::new(Expr::new(ExprKind::Literal(Value::Int64(n)))),
        })
    }

    fn count_star() -> Expr {
        Expr::new(ExprKind::Aggregate {
            func: AggregateFunc::CountStar,
            expr: None,
            expr2: None,
            distinct: false,
            order_by: None,
            filter: None,
        })
    }

    fn columns() -> Vec<(Expr, String)> {
        vec![(count_star(), "cnt".into())]
    }

    fn text_row(country: &str, cnt: i64) -> BTreeMap<String, Value> {
        BTreeMap::from([
            ("country".into(), Value::Text(country.into())),
            ("cnt".into(), Value::Int64(cnt)),
        ])
    }

    #[test]
    fn row_passes_having_count_star_gt() {
        let spec = columns();
        assert!(
            row_passes_having(
                &text_row("US", 2),
                &count_star_gt(1),
                &spec,
                &BTreeMap::new()
            )
            .expect("pass")
        );
        assert!(
            !row_passes_having(
                &text_row("UK", 1),
                &count_star_gt(1),
                &spec,
                &BTreeMap::new()
            )
            .expect("fail")
        );
    }

    #[test]
    fn row_passes_having_return_alias_variable() {
        let having = Expr::new(ExprKind::Compare {
            left: Box::new(Expr::var("cnt")),
            op: CmpOp::Gt,
            right: Box::new(Expr::new(ExprKind::Literal(Value::Int64(1)))),
        });
        let spec = columns();
        assert!(
            row_passes_having(&text_row("US", 2), &having, &spec, &BTreeMap::new()).expect("pass")
        );
        assert!(
            !row_passes_having(&text_row("UK", 1), &having, &spec, &BTreeMap::new()).expect("fail")
        );
    }
}
