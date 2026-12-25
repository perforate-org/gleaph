//! `PlanOp::Aggregate` execution: grouping, accumulator state, and row slots for
//! post-aggregate `Project` (`ExprKind::Aggregate` resolution).

use std::collections::HashMap;

use super::error::PlanQueryError;
use super::executor::{PlanBinding, PlanRow};
use leaph_gql::ast::{AggregateFunc, Expr, ExprKind};
use leaph_gql::{GroupKey, Value};
use leaph_gql_eval::aggregate::{Accumulator, Duplicates, Operands};
use leaph_gql_eval::scalar::truthy;
use leaph_gql_eval::sort_order::SortKey;
use leaph_gql_planner::plan::AggregateSpec;

/// Row expression evaluation used while updating aggregate accumulators.
pub(crate) trait PlanRowExprEval {
    fn eval_expr_for_row(&self, row: &PlanRow, expr: &Expr) -> Result<Value, PlanQueryError>;

    /// When set, folds one aggregate operand over a variable-length edge group in-row
    /// (e.g. `SUM(e.distance)` with `e` bound to [`PlanBinding::EdgeGroup`]).
    fn try_eval_horizontal_sum_operand(
        &self,
        _row: &PlanRow,
        _expr: &Expr,
    ) -> Result<Option<Value>, PlanQueryError> {
        Ok(None)
    }

    /// Sort-key evaluation for aggregate-local `ORDER BY` (mirrors executor sort rows).
    fn eval_sort_key_for_row(&self, row: &PlanRow, expr: &Expr) -> Result<Value, PlanQueryError> {
        self.eval_expr_for_row(row, expr)
    }
}

/// Stable row key for a precomputed aggregate value (matches `AggregateSpec` order).
pub(crate) fn aggregate_slot_key(index: usize) -> String {
    format!("__gleaph_agg_{index}")
}

pub(crate) fn validate_aggregate_specs(specs: &[AggregateSpec]) -> Result<(), PlanQueryError> {
    for spec in specs {
        validate_one_aggregate_spec(spec)?;
    }
    Ok(())
}

fn validate_one_aggregate_spec(spec: &AggregateSpec) -> Result<(), PlanQueryError> {
    match spec.func {
        AggregateFunc::CountStar => {
            if spec.expr.is_some() {
                return Err(PlanQueryError::UnsupportedOp(
                    "Aggregate.count_star_with_expr",
                ));
            }
            if spec.expr2.is_some() {
                return Err(PlanQueryError::UnsupportedOp("Aggregate.expr2"));
            }
        }
        AggregateFunc::Count => {
            if spec.expr.is_none() {
                return Err(PlanQueryError::UnsupportedOp(
                    "Aggregate.count_without_expr",
                ));
            }
            if spec.expr2.is_some() {
                return Err(PlanQueryError::UnsupportedOp("Aggregate.expr2"));
            }
        }
        AggregateFunc::Sum => {
            if spec.expr.is_none() {
                return Err(PlanQueryError::UnsupportedOp("Aggregate.sum_without_expr"));
            }
            if spec.expr2.is_some() {
                return Err(PlanQueryError::UnsupportedOp("Aggregate.expr2"));
            }
        }
        AggregateFunc::Min => {
            if spec.expr.is_none() {
                return Err(PlanQueryError::UnsupportedOp("Aggregate.min_without_expr"));
            }
            if spec.expr2.is_some() {
                return Err(PlanQueryError::UnsupportedOp("Aggregate.expr2"));
            }
        }
        AggregateFunc::Max => {
            if spec.expr.is_none() {
                return Err(PlanQueryError::UnsupportedOp("Aggregate.max_without_expr"));
            }
            if spec.expr2.is_some() {
                return Err(PlanQueryError::UnsupportedOp("Aggregate.expr2"));
            }
        }
        AggregateFunc::Avg => {
            if spec.expr.is_none() {
                return Err(PlanQueryError::UnsupportedOp("Aggregate.avg_without_expr"));
            }
            if spec.expr2.is_some() {
                return Err(PlanQueryError::UnsupportedOp("Aggregate.expr2"));
            }
        }
        AggregateFunc::Collect => {
            if spec.expr.is_none() {
                return Err(PlanQueryError::UnsupportedOp(
                    "Aggregate.collect_without_expr",
                ));
            }
            if spec.expr2.is_some() {
                return Err(PlanQueryError::UnsupportedOp("Aggregate.expr2"));
            }
        }
        AggregateFunc::StddevSamp | AggregateFunc::StddevPop => {
            if spec.expr.is_none() {
                return Err(PlanQueryError::UnsupportedOp(
                    "Aggregate.stddev_without_expr",
                ));
            }
            if spec.expr2.is_some() {
                return Err(PlanQueryError::UnsupportedOp("Aggregate.expr2"));
            }
        }
        AggregateFunc::PercentileCont | AggregateFunc::PercentileDisc => {
            if spec.expr.is_none() || spec.expr2.is_none() {
                return Err(PlanQueryError::UnsupportedOp(
                    "Aggregate.percentile_requires_two_args",
                ));
            }
        }
    }

    if spec.order_by.is_some() {
        match spec.func {
            AggregateFunc::Collect
            | AggregateFunc::PercentileCont
            | AggregateFunc::PercentileDisc => {}
            _ => {
                return Err(PlanQueryError::UnsupportedOp("Aggregate.order_by"));
            }
        }
    }

    Ok(())
}

fn opt_box_expr_eq(opt_box: &Option<Box<Expr>>, opt: &Option<Expr>) -> bool {
    match (opt_box, opt) {
        (None, None) => true,
        (Some(a), Some(b)) => a.as_ref() == b,
        _ => false,
    }
}

pub(crate) fn aggregate_expr_matches_spec(expr: &Expr, spec: &AggregateSpec) -> bool {
    let ExprKind::Aggregate {
        func,
        expr: inner,
        distinct,
        expr2,
        order_by,
        filter,
    } = &expr.kind
    else {
        return false;
    };
    *func == spec.func
        && *distinct == spec.distinct
        && opt_box_expr_eq(inner, &spec.expr)
        && opt_box_expr_eq(expr2, &spec.expr2)
        && opt_box_expr_eq(filter, &spec.filter)
        && order_by == &spec.order_by
}

pub(crate) fn resolve_aggregate_from_row(
    row: &PlanRow,
    expr: &Expr,
    specs: &[AggregateSpec],
) -> Result<Value, PlanQueryError> {
    let idx = specs
        .iter()
        .position(|s| aggregate_expr_matches_spec(expr, s))
        .ok_or_else(|| PlanQueryError::UnsupportedExpression {
            expression: "aggregate expression does not match plan".to_owned(),
        })?;
    let key = aggregate_slot_key(idx);
    match row.get(&key) {
        Some(PlanBinding::Value(v)) => Ok(v.clone()),
        Some(_) => Err(PlanQueryError::InvalidExpressionValue { expression: key }),
        None => Err(PlanQueryError::MissingBinding { variable: key }),
    }
}

fn passes_aggregate_filter<E: PlanRowExprEval>(
    eval: &E,
    row: &PlanRow,
    spec: &AggregateSpec,
) -> Result<bool, PlanQueryError> {
    if let Some(f) = &spec.filter {
        let v = eval.eval_expr_for_row(row, f)?;
        Ok(truthy(v).map_err(PlanQueryError::from)? == Some(true))
    } else {
        Ok(true)
    }
}

/// One row as one aggregate reads it.
struct RowOperands<'a, E> {
    eval: &'a E,
    row: &'a PlanRow,
    spec: &'a AggregateSpec,
}

impl<E: PlanRowExprEval> RowOperands<'_, E> {
    fn read(&self, operand: Option<&Expr>) -> Result<Value, PlanQueryError> {
        let expr = operand.ok_or(PlanQueryError::UnsupportedOp("Aggregate.missing_operand"))?;
        self.eval.eval_expr_for_row(self.row, expr)
    }
}

impl<E: PlanRowExprEval> Operands for RowOperands<'_, E> {
    type Error = PlanQueryError;

    fn value(&self) -> Result<Value, PlanQueryError> {
        if self.spec.func == AggregateFunc::Sum
            && let Some(expr) = &self.spec.expr
            && let Some(value) = self.eval.try_eval_horizontal_sum_operand(self.row, expr)?
        {
            return Ok(value);
        }
        self.read(self.spec.expr.as_ref())
    }

    fn fraction(&self) -> Result<Value, PlanQueryError> {
        self.read(self.spec.expr2.as_ref())
    }

    fn sort_keys(&self) -> Result<Vec<Value>, PlanQueryError> {
        self.spec
            .order_by
            .iter()
            .flat_map(|order_by| &order_by.items)
            .map(|item| self.eval.eval_sort_key_for_row(self.row, &item.expr))
            .collect()
    }
}

fn accumulators(specs: &[AggregateSpec]) -> Result<Vec<Accumulator>, PlanQueryError> {
    specs
        .iter()
        .map(|spec| {
            let duplicates = if spec.distinct {
                Duplicates::Drop
            } else {
                Duplicates::Keep
            };
            let order = spec
                .order_by
                .iter()
                .flat_map(|order_by| &order_by.items)
                .map(SortKey::from)
                .collect();
            Ok(Accumulator::new(spec.func, duplicates, order)?)
        })
        .collect()
}

fn fold_row<E: PlanRowExprEval>(
    accumulators: &mut [Accumulator],
    specs: &[AggregateSpec],
    eval: &E,
    row: &PlanRow,
) -> Result<(), PlanQueryError> {
    for (accumulator, spec) in accumulators.iter_mut().zip(specs) {
        if passes_aggregate_filter(eval, row, spec)? {
            accumulator.update(&RowOperands { eval, row, spec })?;
        }
    }
    Ok(())
}

struct GroupBucket {
    rep_row: PlanRow,
    accumulators: Vec<Accumulator>,
}

pub(crate) fn execute_aggregate<E: PlanRowExprEval>(
    rows: Vec<PlanRow>,
    group_by: &[Expr],
    aggregates: &[AggregateSpec],
    eval: &E,
) -> Result<Vec<PlanRow>, PlanQueryError> {
    validate_aggregate_specs(aggregates)?;

    if group_by.is_empty() && rows.is_empty() {
        return execute_aggregate_empty_global(aggregates);
    }

    let mut groups: Vec<GroupBucket> = Vec::new();
    let mut places: HashMap<Vec<GroupKey>, usize> = HashMap::new();

    for row in rows {
        let key = group_by
            .iter()
            .map(|e| eval.eval_expr_for_row(&row, e).map(GroupKey::from))
            .collect::<Result<Vec<_>, _>>()?;
        let place = *places.entry(key).or_insert(groups.len());

        if let Some(group) = groups.get_mut(place) {
            fold_row(&mut group.accumulators, aggregates, eval, &row)?;
        } else {
            let mut accumulators = accumulators(aggregates)?;
            fold_row(&mut accumulators, aggregates, eval, &row)?;
            groups.push(GroupBucket {
                rep_row: row,
                accumulators,
            });
        }
    }

    groups.into_iter().map(finalize_aggregate_row).collect()
}

fn execute_aggregate_empty_global(
    aggregates: &[AggregateSpec],
) -> Result<Vec<PlanRow>, PlanQueryError> {
    let row = finalize_aggregate_row(GroupBucket {
        rep_row: PlanRow::new(),
        accumulators: accumulators(aggregates)?,
    })?;
    Ok(vec![row])
}

fn finalize_aggregate_row(bucket: GroupBucket) -> Result<PlanRow, PlanQueryError> {
    let GroupBucket {
        mut rep_row,
        accumulators,
        ..
    } = bucket;

    for (index, accumulator) in accumulators.into_iter().enumerate() {
        let value = accumulator.finish()?;
        rep_row.introduce(aggregate_slot_key(index), PlanBinding::Value(value))?;
    }
    Ok(rep_row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use leaph_gql::ast::{AggregateFunc, CmpOp, OrderByClause, SortDirection};
    use leaph_gql::token::Span;
    use leaph_gql::value::cmp::compare_values;
    use leaph_gql_eval::scalar::eval_compare_expr;
    use std::cmp::Ordering;
    use std::collections::BTreeMap;

    /// Minimal row evaluator for unit tests: `Variable` and `PropertyAccess` on
    /// `Variable` where the binding is [`PlanBinding::Value`] (including `Value::Record`).
    struct TestRowEval;

    fn record_field(value: &Value, property: &str) -> Value {
        match value {
            Value::Record(fields) => fields
                .iter()
                .find(|(name, _)| name == property)
                .map_or(Value::Null, |(_, value)| value.clone()),
            _ => Value::Null,
        }
    }

    impl PlanRowExprEval for TestRowEval {
        fn eval_expr_for_row(&self, row: &PlanRow, expr: &Expr) -> Result<Value, PlanQueryError> {
            match &expr.kind {
                ExprKind::Variable(name) => match row.get(name) {
                    Some(PlanBinding::Value(v)) => Ok(v.clone()),
                    Some(_) => Err(PlanQueryError::UnsupportedExpression {
                        expression: "test row eval: non-value binding".to_owned(),
                    }),
                    None => Err(PlanQueryError::MissingBinding {
                        variable: name.clone(),
                    }),
                },
                ExprKind::PropertyAccess { expr, property } => {
                    if let ExprKind::Variable(name) = &expr.kind {
                        let base = match row.get(name) {
                            Some(PlanBinding::Value(v)) => v,
                            Some(_) => {
                                return Err(PlanQueryError::UnsupportedExpression {
                                    expression: "test row eval: property base".to_owned(),
                                });
                            }
                            None => {
                                return Err(PlanQueryError::MissingBinding {
                                    variable: name.clone(),
                                });
                            }
                        };
                        Ok(record_field(base, property))
                    } else {
                        let base = self.eval_expr_for_row(row, expr)?;
                        Ok(record_field(&base, property))
                    }
                }
                ExprKind::Literal(v) => Ok(v.clone()),
                ExprKind::Compare { left, op, right } => {
                    let l = self.eval_expr_for_row(row, left)?;
                    let r = self.eval_expr_for_row(row, right)?;
                    eval_compare_expr(l, *op, r).map_err(PlanQueryError::from)
                }
                ExprKind::Paren(inner) => self.eval_expr_for_row(row, inner),
                _ => Err(PlanQueryError::UnsupportedExpression {
                    expression: format!("test row eval: {:?}", expr.kind),
                }),
            }
        }
    }

    fn spec(
        func: AggregateFunc,
        expr: Option<Expr>,
        expr2: Option<Expr>,
        distinct: bool,
        filter: Option<Expr>,
        order_by: Option<OrderByClause>,
    ) -> AggregateSpec {
        AggregateSpec {
            func,
            expr,
            expr2,
            distinct,
            filter,
            order_by,
            alias: None,
        }
    }

    fn prop(var: &str, field: &str) -> Expr {
        Expr::new(ExprKind::PropertyAccess {
            expr: Box::new(Expr::new(ExprKind::Variable(var.to_owned()))),
            property: field.to_owned(),
        })
    }

    fn row_value(name: &str, v: Value) -> PlanRow {
        BTreeMap::from([(name.to_owned(), PlanBinding::Value(v))]).into()
    }

    #[test]
    fn aggregate_slot_key_is_stable() {
        assert_eq!(aggregate_slot_key(0), "__gleaph_agg_0");
        assert_eq!(aggregate_slot_key(2), "__gleaph_agg_2");
    }

    #[test]
    fn validate_aggregate_specs_accepts_count_star_without_expr() {
        assert!(
            validate_aggregate_specs(&[spec(
                AggregateFunc::CountStar,
                None,
                None,
                false,
                None,
                None
            )])
            .is_ok()
        );
    }

    #[test]
    fn validate_aggregate_specs_rejects_sum_without_expr() {
        let err =
            validate_aggregate_specs(&[spec(AggregateFunc::Sum, None, None, false, None, None)])
                .unwrap_err();
        assert!(matches!(
            err,
            PlanQueryError::UnsupportedOp("Aggregate.sum_without_expr")
        ));
    }

    #[test]
    fn validate_aggregate_specs_rejects_unknown_order_by_on_sum() {
        let ob = OrderByClause {
            span: Span::DUMMY,
            items: vec![leaph_gql::ast::SortItem {
                span: Span::DUMMY,
                expr: Expr::new(ExprKind::Variable("x".into())),
                direction: None,
                null_order: None,
            }],
        };
        let err = validate_aggregate_specs(&[spec(
            AggregateFunc::Sum,
            Some(prop("n", "v")),
            None,
            false,
            None,
            Some(ob),
        )])
        .unwrap_err();
        assert!(matches!(
            err,
            PlanQueryError::UnsupportedOp("Aggregate.order_by")
        ));
    }

    #[test]
    fn aggregate_expr_matches_spec_respects_fields() {
        let inner = prop("n", "x");
        let spec = spec(
            AggregateFunc::Sum,
            Some(inner.clone()),
            None,
            true,
            None,
            None,
        );
        let matching = Expr::new(ExprKind::Aggregate {
            func: AggregateFunc::Sum,
            expr: Some(Box::new(inner.clone())),
            expr2: None,
            distinct: true,
            order_by: None,
            filter: None,
        });
        assert!(aggregate_expr_matches_spec(&matching, &spec));

        let wrong_distinct = Expr::new(ExprKind::Aggregate {
            func: AggregateFunc::Sum,
            expr: Some(Box::new(inner.clone())),
            expr2: None,
            distinct: false,
            order_by: None,
            filter: None,
        });
        assert!(!aggregate_expr_matches_spec(&wrong_distinct, &spec));
    }

    #[test]
    fn resolve_aggregate_from_row_reads_slot() {
        let specs = vec![spec(
            AggregateFunc::CountStar,
            None,
            None,
            false,
            None,
            None,
        )];
        let agg_expr = Expr::new(ExprKind::Aggregate {
            func: AggregateFunc::CountStar,
            expr: None,
            expr2: None,
            distinct: false,
            order_by: None,
            filter: None,
        });
        let mut row = PlanRow::new();
        row.introduce(aggregate_slot_key(0), PlanBinding::Value(Value::Int64(7)))
            .expect("fresh test binding");
        let v = resolve_aggregate_from_row(&row, &agg_expr, &specs).expect("resolve");
        assert_eq!(v, Value::Int64(7));
    }

    #[test]
    fn resolve_aggregate_from_row_errors_when_slot_missing() {
        let specs = vec![spec(
            AggregateFunc::CountStar,
            None,
            None,
            false,
            None,
            None,
        )];
        let agg_expr = Expr::new(ExprKind::Aggregate {
            func: AggregateFunc::CountStar,
            expr: None,
            expr2: None,
            distinct: false,
            order_by: None,
            filter: None,
        });
        let row = PlanRow::new();
        let err = resolve_aggregate_from_row(&row, &agg_expr, &specs).unwrap_err();
        assert!(matches!(err, PlanQueryError::MissingBinding { .. }));
    }

    #[test]
    fn execute_aggregate_global_count_star_over_rows() {
        let eval = TestRowEval;
        let rows = vec![row_value("n", Value::Null), row_value("n", Value::Null)];
        let out = execute_aggregate(
            rows,
            &[],
            &[spec(
                AggregateFunc::CountStar,
                None,
                None,
                false,
                None,
                None,
            )],
            &eval,
        )
        .expect("agg");
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].get(&aggregate_slot_key(0)),
            Some(&PlanBinding::Value(Value::Int64(2)))
        );
    }

    #[test]
    fn execute_aggregate_empty_global_emits_one_row_with_zero_count_star() {
        let eval = TestRowEval;
        let out = execute_aggregate(
            vec![],
            &[],
            &[spec(
                AggregateFunc::CountStar,
                None,
                None,
                false,
                None,
                None,
            )],
            &eval,
        )
        .expect("empty global");
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].get(&aggregate_slot_key(0)),
            Some(&PlanBinding::Value(Value::Int64(0)))
        );
    }

    #[test]
    fn execute_aggregate_grouped_empty_input_yields_no_groups() {
        let eval = TestRowEval;
        let g = Expr::new(ExprKind::Variable("g".to_owned()));
        let out = execute_aggregate(
            vec![],
            &[g],
            &[spec(
                AggregateFunc::CountStar,
                None,
                None,
                false,
                None,
                None,
            )],
            &eval,
        )
        .expect("no rows");
        assert!(out.is_empty());
    }

    #[test]
    fn execute_aggregate_groups_by_variable_and_sums_property() {
        let eval = TestRowEval;
        let dept = Expr::new(ExprKind::Variable("dept".to_owned()));
        let mut r1 = row_value(
            "n",
            Value::Record(vec![
                ("v".to_owned(), Value::Int64(10)),
                ("dept".to_owned(), Value::Text("A".into())),
            ]),
        );
        r1.introduce(
            "dept".to_owned(),
            PlanBinding::Value(Value::Text("A".into())),
        )
        .expect("fresh test binding");
        let mut r2 = row_value(
            "n",
            Value::Record(vec![
                ("v".to_owned(), Value::Int64(20)),
                ("dept".to_owned(), Value::Text("B".into())),
            ]),
        );
        r2.introduce(
            "dept".to_owned(),
            PlanBinding::Value(Value::Text("B".into())),
        )
        .expect("fresh test binding");
        let mut r3 = row_value(
            "n",
            Value::Record(vec![
                ("v".to_owned(), Value::Int64(5)),
                ("dept".to_owned(), Value::Text("A".into())),
            ]),
        );
        r3.introduce(
            "dept".to_owned(),
            PlanBinding::Value(Value::Text("A".into())),
        )
        .expect("fresh test binding");
        use std::slice::from_ref;

        let out = execute_aggregate(
            vec![r1, r2, r3],
            from_ref(&dept),
            &[
                spec(AggregateFunc::CountStar, None, None, false, None, None),
                spec(
                    AggregateFunc::Sum,
                    Some(prop("n", "v")),
                    None,
                    false,
                    None,
                    None,
                ),
            ],
            &eval,
        )
        .expect("grouped");
        assert_eq!(out.len(), 2);
        let mut keys: Vec<_> = out
            .iter()
            .map(|row| {
                row.get("dept").and_then(|b| match b {
                    PlanBinding::Value(v) => Some(v.clone()),
                    _ => None,
                })
            })
            .collect();
        keys.sort_by(|a, b| match (a, b) {
            (Some(va), Some(vb)) => compare_values(va, vb).unwrap_or(Ordering::Equal),
            _ => Ordering::Equal,
        });
        assert_eq!(keys[0].as_ref().unwrap(), &Value::Text("A".into()));
        assert_eq!(keys[1].as_ref().unwrap(), &Value::Text("B".into()));
        let row_a = out
            .iter()
            .find(|row| {
                matches!(
                    row.get("dept"),
                    Some(PlanBinding::Value(Value::Text(s))) if s == "A"
                )
            })
            .expect("row A");
        assert_eq!(
            row_a.get(&aggregate_slot_key(0)),
            Some(&PlanBinding::Value(Value::Int64(2)))
        );
        assert_eq!(
            row_a.get(&aggregate_slot_key(1)),
            Some(&PlanBinding::Value(Value::Int64(15)))
        );
        let row_b = out
            .iter()
            .find(|row| {
                matches!(
                    row.get("dept"),
                    Some(PlanBinding::Value(Value::Text(s))) if s == "B"
                )
            })
            .expect("row B");
        assert_eq!(
            row_b.get(&aggregate_slot_key(0)),
            Some(&PlanBinding::Value(Value::Int64(1)))
        );
        assert_eq!(
            row_b.get(&aggregate_slot_key(1)),
            Some(&PlanBinding::Value(Value::Int64(20)))
        );
    }

    #[test]
    fn execute_aggregate_count_distinct_on_property() {
        let eval = TestRowEval;
        let v_expr = prop("n", "k");
        let r1 = row_value("n", Value::Record(vec![("k".to_owned(), Value::Int64(1))]));
        let r2 = row_value("n", Value::Record(vec![("k".to_owned(), Value::Int64(1))]));
        let r3 = row_value("n", Value::Record(vec![("k".to_owned(), Value::Int64(2))]));
        let out = execute_aggregate(
            vec![r1, r2, r3],
            &[],
            &[spec(
                AggregateFunc::Count,
                Some(v_expr),
                None,
                true,
                None,
                None,
            )],
            &eval,
        )
        .expect("count distinct");
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].get(&aggregate_slot_key(0)),
            Some(&PlanBinding::Value(Value::Int64(2)))
        );
    }

    #[test]
    fn groups_go_by_the_rule_of_equality() {
        let rows = [
            Value::Int64(5),
            Value::Float64(5.0),
            Value::Null,
            Value::Int64(6),
            Value::Null,
        ]
        .map(|value| row_value("v", value));
        let out = execute_aggregate(
            rows.to_vec(),
            &[Expr::var("v")],
            &[spec(
                AggregateFunc::CountStar,
                None,
                None,
                false,
                None,
                None,
            )],
            &TestRowEval,
        )
        .expect("groups");
        let groups: Vec<_> = out
            .iter()
            .map(|row| (row.get("v"), row.get(&aggregate_slot_key(0))))
            .collect();
        let value = |value| PlanBinding::Value(value);
        assert_eq!(
            groups,
            [
                (Some(&value(Value::Int64(5))), Some(&value(Value::Int64(2)))),
                (Some(&value(Value::Null)), Some(&value(Value::Int64(2)))),
                (Some(&value(Value::Int64(6))), Some(&value(Value::Int64(1)))),
            ]
        );
    }

    #[test]
    fn collect_includes_null_and_respects_order_by() {
        let eval = TestRowEval;
        let ob = OrderByClause {
            span: Span::DUMMY,
            items: vec![leaph_gql::ast::SortItem {
                span: Span::DUMMY,
                expr: Expr::new(ExprKind::Variable("ord".into())),
                direction: Some(SortDirection::Asc),
                null_order: None,
            }],
        };
        let mut a = row_value("v", Value::Int64(2));
        a.introduce("ord".into(), PlanBinding::Value(Value::Int64(2)))
            .expect("fresh test binding");
        let mut b = row_value("v", Value::Null);
        b.introduce("ord".into(), PlanBinding::Value(Value::Int64(1)))
            .expect("fresh test binding");
        let out = execute_aggregate(
            vec![a, b],
            &[],
            &[spec(
                AggregateFunc::Collect,
                Some(Expr::new(ExprKind::Variable("v".into()))),
                None,
                false,
                None,
                Some(ob),
            )],
            &eval,
        )
        .expect("collect");
        match out[0].get(&aggregate_slot_key(0)).unwrap() {
            PlanBinding::Value(Value::List(items)) => {
                assert_eq!(items.len(), 2);
                assert_eq!(items[0], Value::Null);
                assert_eq!(items[1], Value::Int64(2));
            }
            other => panic!("expected list: {other:?}"),
        }
    }

    #[test]
    fn count_star_with_filter_skips_rows() {
        let eval = TestRowEval;
        let filter = Expr::new(ExprKind::Compare {
            left: Box::new(Expr::new(ExprKind::Variable("flag".into()))),
            op: CmpOp::Eq,
            right: Box::new(Expr::new(ExprKind::Literal(Value::Bool(true)))),
        });
        let mut r1 = row_value("flag", Value::Bool(false));
        let mut r2 = row_value("flag", Value::Bool(true));
        r1.introduce("x".into(), PlanBinding::Value(Value::Int64(1)))
            .expect("fresh test binding");
        r2.introduce("x".into(), PlanBinding::Value(Value::Int64(2)))
            .expect("fresh test binding");
        let out = execute_aggregate(
            vec![r1, r2],
            &[],
            &[spec(
                AggregateFunc::CountStar,
                None,
                None,
                false,
                Some(filter),
                None,
            )],
            &eval,
        )
        .expect("filtered count");
        assert_eq!(
            out[0].get(&aggregate_slot_key(0)),
            Some(&PlanBinding::Value(Value::Int64(1)))
        );
    }

    #[test]
    fn stddev_pop_two_values() {
        let eval = TestRowEval;
        let out = execute_aggregate(
            vec![
                row_value("x", Value::Int64(10)),
                row_value("x", Value::Int64(30)),
            ],
            &[],
            &[spec(
                AggregateFunc::StddevPop,
                Some(Expr::new(ExprKind::Variable("x".into()))),
                None,
                false,
                None,
                None,
            )],
            &eval,
        )
        .expect("stddev");
        let v = out[0].get(&aggregate_slot_key(0)).unwrap();
        if let PlanBinding::Value(Value::Float64(f)) = v {
            assert!((f - 10.0).abs() < 1e-9);
        } else {
            panic!("expected float: {v:?}");
        }
    }

    /// These lock the percentile fraction contract's three fail-closed arms so a future relaxation
    /// cannot happen silently.
    #[test]
    fn percentile_fraction_must_be_finite_and_within_the_unit_interval() {
        let eval = TestRowEval;
        for (literal, expected) in [
            (
                Value::Float64(1.5),
                "aggregate: percentile fraction must be in [0, 1]",
            ),
            (
                Value::Float64(-0.1),
                "aggregate: percentile fraction must be in [0, 1]",
            ),
            (
                Value::Float64(f64::INFINITY),
                "aggregate: percentile fraction must be finite",
            ),
            (
                Value::Float64(f64::NAN),
                "aggregate: percentile fraction must be finite",
            ),
        ] {
            let error = execute_aggregate(
                vec![row_value("v", Value::Int64(10))],
                &[],
                &[spec(
                    AggregateFunc::PercentileCont,
                    Some(Expr::new(ExprKind::Variable("v".into()))),
                    Some(Expr::new(ExprKind::Literal(literal))),
                    false,
                    None,
                    None,
                )],
                &eval,
            )
            .expect_err("an out-of-contract fraction must fail closed");
            assert!(
                matches!(&error, PlanQueryError::InvalidExpressionValue { expression } if expression == expected),
                "unexpected error: {error:?}"
            );
        }
    }

    /// A fraction that varies per row has no single meaning for the group, so it fails closed instead of picking one.
    #[test]
    fn percentile_fraction_must_be_constant_per_group() {
        let eval = TestRowEval;
        let error = execute_aggregate(
            vec![
                BTreeMap::from([
                    ("v".to_owned(), PlanBinding::Value(Value::Int64(10))),
                    ("p".to_owned(), PlanBinding::Value(Value::Float64(0.25))),
                ])
                .into(),
                BTreeMap::from([
                    ("v".to_owned(), PlanBinding::Value(Value::Int64(30))),
                    ("p".to_owned(), PlanBinding::Value(Value::Float64(0.75))),
                ])
                .into(),
            ],
            &[],
            &[spec(
                AggregateFunc::PercentileCont,
                Some(Expr::new(ExprKind::Variable("v".into()))),
                // A row-varying fraction: each row binds a different value, which has no single group meaning.
                Some(Expr::new(ExprKind::Variable("p".into()))),
                false,
                None,
                None,
            )],
            &eval,
        )
        .expect_err("a row-varying fraction must fail closed");
        assert!(
            matches!(&error, PlanQueryError::UnsupportedExpression { expression } if expression.contains("constant per group")),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn percentile_cont_median() {
        let eval = TestRowEval;
        let p = Expr::new(ExprKind::Literal(Value::Float64(0.5)));
        let out = execute_aggregate(
            vec![
                row_value("v", Value::Int64(10)),
                row_value("v", Value::Int64(30)),
            ],
            &[],
            &[spec(
                AggregateFunc::PercentileCont,
                Some(Expr::new(ExprKind::Variable("v".into()))),
                Some(p),
                false,
                None,
                None,
            )],
            &eval,
        )
        .expect("pct");
        let v = out[0].get(&aggregate_slot_key(0)).unwrap();
        if let PlanBinding::Value(Value::Float64(f)) = v {
            assert!((f - 20.0).abs() < 1e-9);
        } else {
            panic!("expected float: {v:?}");
        }
    }
}
