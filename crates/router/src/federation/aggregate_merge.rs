//! Cross-shard aggregate merge for federated `PlanOp::Aggregate` queries.
//!
//! When each graph shard returns partial aggregate rows, the router merges by GROUP BY key and
//! re-applies commutative aggregate functions (COUNT/COUNT(*)/SUM/MIN/MAX). Non-mergeable
//! aggregates fall back to union row merge.

use std::collections::BTreeMap;

use gleaph_gql::Value;
use gleaph_gql::ast::{AggregateFunc, Expr, ExprKind};
use gleaph_gql::value::cmp::compare_values;
use gleaph_gql_ic::{GqlWireRows, GqlWireValue};
use gleaph_gql_planner::plan::{AggregateSpec, PhysicalPlan, PlanOp, ProjectColumn};
use gleaph_gql_planner::wire::encode_block_plans;

/// How partial shard results should be merged on the router.
#[derive(Clone, Debug, PartialEq)]
pub enum FederatedMergeMode {
    /// Independent fragments: concatenate row batches and sum per-shard row counts.
    UnionRows,
    /// Partial aggregates: group by key columns and merge metric columns.
    Aggregate(FederatedAggregateMerge),
}

/// Column layout for merging partial aggregate rows across shards.
#[derive(Clone, Debug, PartialEq)]
pub struct FederatedAggregateMerge {
    pub group_key_columns: Vec<String>,
    pub aggregate_columns: Vec<AggregateMergeColumn>,
    /// Post-aggregate `HAVING` predicate (from `PlanOp::Filter` after `Aggregate`).
    pub having: Option<Expr>,
}

/// One aggregate metric column in the post-aggregate `Project` output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AggregateMergeColumn {
    pub name: String,
    pub func: AggregateFunc,
}

/// Derive merge mode from physical plans (last plan with a mergeable aggregate wins).
pub fn federated_merge_mode_from_plans(
    plans: &[gleaph_gql_planner::plan::PhysicalPlan],
) -> FederatedMergeMode {
    plans
        .iter()
        .rev()
        .find_map(|plan| federated_merge_mode_from_ops(plan.ops()))
        .unwrap_or(FederatedMergeMode::UnionRows)
}

/// Derive merge mode from a single plan's operator list.
pub fn federated_merge_mode_from_ops(ops: &[PlanOp]) -> Option<FederatedMergeMode> {
    for (idx, op) in ops.iter().enumerate() {
        let PlanOp::Aggregate {
            group_by,
            aggregates,
        } = op
        else {
            continue;
        };
        if !aggregates_are_mergeable(aggregates) {
            return None;
        }
        let (project_columns, having) = aggregate_sink_after_aggregate(ops, idx)?;
        let spec = build_aggregate_merge_spec(group_by, project_columns, having)?;
        return Some(FederatedMergeMode::Aggregate(spec));
    }
    None
}

fn aggregates_are_mergeable(aggregates: &[AggregateSpec]) -> bool {
    aggregates.iter().all(|spec| {
        !spec.distinct
            && spec.filter.is_none()
            && spec.order_by.is_none()
            && spec.expr2.is_none()
            && matches!(
                spec.func,
                AggregateFunc::CountStar
                    | AggregateFunc::Count
                    | AggregateFunc::Sum
                    | AggregateFunc::Min
                    | AggregateFunc::Max
            )
    })
}

fn aggregate_sink_after_aggregate(
    ops: &[PlanOp],
    aggregate_idx: usize,
) -> Option<(&[ProjectColumn], Option<Expr>)> {
    let mut having = None;
    for op in ops.get(aggregate_idx + 1..)? {
        match op {
            PlanOp::Filter { condition } if having.is_none() => {
                having = Some(condition.clone());
            }
            PlanOp::Project { columns, .. } => return Some((columns.as_slice(), having)),
            _ => break,
        }
    }
    None
}

fn build_aggregate_merge_spec(
    group_by: &[gleaph_gql::ast::Expr],
    project_columns: &[ProjectColumn],
    having: Option<Expr>,
) -> Option<FederatedAggregateMerge> {
    let mut group_key_columns = Vec::new();
    let mut aggregate_columns = Vec::new();

    for column in project_columns {
        let name = project_column_name(column)?;
        if let ExprKind::Aggregate { func, .. } = &column.expr.kind {
            aggregate_columns.push(AggregateMergeColumn { name, func: *func });
        } else if !group_by.is_empty() {
            group_key_columns.push(name);
        }
    }

    if aggregate_columns.is_empty() {
        return None;
    }
    Some(FederatedAggregateMerge {
        group_key_columns,
        aggregate_columns,
        having,
    })
}

/// Remove post-aggregate `HAVING` (`Filter` immediately after `Aggregate`) from a plan.
pub fn strip_post_aggregate_having(plan: &mut PhysicalPlan) -> bool {
    let mut stripped = false;
    let mut new_ops = Vec::with_capacity(plan.ops().len());
    let mut idx = 0;
    while idx < plan.ops().len() {
        if let PlanOp::Aggregate { .. } = plan.ops()[idx] {
            new_ops.push(plan.ops()[idx].clone());
            idx += 1;
            if let Some(PlanOp::Filter { .. }) = plan.ops().get(idx) {
                stripped = true;
                idx += 1;
            }
            continue;
        }
        new_ops.push(plan.ops()[idx].clone());
        idx += 1;
    }
    if stripped {
        *plan.ops_mut() = new_ops;
    }
    stripped
}

/// Re-encode plans for shard dispatch with post-aggregate `HAVING` stripped.
///
/// Single-shard execution keeps the original plan so `HAVING` runs locally.
pub fn federated_dispatch_plan_blob(
    shard_count: usize,
    plan_blob: &[u8],
    plans: &[PhysicalPlan],
    requires_write_path: bool,
) -> Result<Vec<u8>, String> {
    if shard_count <= 1 {
        return Ok(plan_blob.to_vec());
    }
    let merge_mode = federated_merge_mode_from_plans(plans);
    let FederatedMergeMode::Aggregate(spec) = merge_mode else {
        return Ok(plan_blob.to_vec());
    };
    if spec.having.is_none() {
        return Ok(plan_blob.to_vec());
    }
    let mut dispatch_plans = plans.to_vec();
    for plan in &mut dispatch_plans {
        strip_post_aggregate_having(plan);
    }
    encode_block_plans(&dispatch_plans, requires_write_path).map_err(|e| e.to_string())
}

fn project_column_name(column: &ProjectColumn) -> Option<String> {
    column
        .alias
        .as_ref()
        .map(std::string::ToString::to_string)
        .or_else(|| match &column.expr.kind {
            ExprKind::Variable(var) => Some(var.clone()),
            _ => None,
        })
}

/// Merge two optional row batches using aggregate semantics.
pub fn merge_optional_aggregate_blobs(
    acc: Option<Vec<u8>>,
    next: Option<Vec<u8>>,
    spec: &FederatedAggregateMerge,
) -> Result<Option<Vec<u8>>, String> {
    match (acc, next) {
        (None, None) => Ok(None),
        (Some(blob), None) | (None, Some(blob)) => Ok(Some(blob)),
        (Some(left), Some(right)) => Ok(Some(merge_aggregate_blobs(&left, &right, spec)?)),
    }
}

/// Merge two row batches by GROUP BY key and aggregate metric columns.
pub fn merge_aggregate_blobs(
    left: &[u8],
    right: &[u8],
    spec: &FederatedAggregateMerge,
) -> Result<Vec<u8>, String> {
    let left_rows = GqlWireRows::decode_blob(left)
        .map_err(|e| e.to_string())?
        .try_into_value_rows()
        .map_err(|e| e.to_string())?;
    let right_rows = GqlWireRows::decode_blob(right)
        .map_err(|e| e.to_string())?
        .try_into_value_rows()
        .map_err(|e| e.to_string())?;
    let merged = merge_aggregate_value_rows(&left_rows, &right_rows, spec)?;
    GqlWireRows::try_from_value_rows(&merged)
        .map_err(|e| e.to_string())?
        .encode_blob()
        .map_err(|e| e.to_string())
}

fn merge_aggregate_value_rows(
    left: &[BTreeMap<String, Value>],
    right: &[BTreeMap<String, Value>],
    spec: &FederatedAggregateMerge,
) -> Result<Vec<BTreeMap<String, Value>>, String> {
    let mut groups: BTreeMap<Vec<u8>, MergedAggregateGroup> = BTreeMap::new();
    for row in left.iter().chain(right.iter()) {
        ingest_aggregate_row(&mut groups, row, spec)?;
    }
    let mut out: Vec<BTreeMap<String, Value>> = groups
        .into_values()
        .map(|group| group.into_output_row(spec))
        .collect();
    out.sort_by(|left, right| compare_output_rows(left, right, spec));
    Ok(out)
}

#[derive(Clone, Debug)]
struct MergedAggregateGroup {
    group_values: Vec<Value>,
    metrics: Vec<Option<Value>>,
}

impl MergedAggregateGroup {
    fn new(spec: &FederatedAggregateMerge, row: &BTreeMap<String, Value>) -> Result<Self, String> {
        let group_values = spec
            .group_key_columns
            .iter()
            .map(|column| {
                row.get(column)
                    .cloned()
                    .ok_or_else(|| format!("missing group key column `{column}`"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self {
            group_values,
            metrics: vec![None; spec.aggregate_columns.len()],
        })
    }

    fn into_output_row(self, spec: &FederatedAggregateMerge) -> BTreeMap<String, Value> {
        let mut row = BTreeMap::new();
        for (column, value) in spec.group_key_columns.iter().zip(self.group_values) {
            row.insert(column.clone(), value);
        }
        for (column, value) in spec.aggregate_columns.iter().zip(self.metrics) {
            row.insert(column.name.clone(), value.unwrap_or(Value::Null));
        }
        row
    }
}

fn ingest_aggregate_row(
    groups: &mut BTreeMap<Vec<u8>, MergedAggregateGroup>,
    row: &BTreeMap<String, Value>,
    spec: &FederatedAggregateMerge,
) -> Result<(), String> {
    let key = encode_group_key(row, spec)?;
    if !groups.contains_key(&key) {
        groups.insert(key.clone(), MergedAggregateGroup::new(spec, row)?);
    }
    let entry = groups.get_mut(&key).expect("group key inserted above");
    for (idx, column) in spec.aggregate_columns.iter().enumerate() {
        let value = row
            .get(&column.name)
            .ok_or_else(|| format!("missing aggregate column `{}`", column.name))?;
        entry.metrics[idx] = Some(merge_metric_value(
            entry.metrics[idx].as_ref(),
            value,
            column.func,
        )?);
    }
    Ok(())
}

fn encode_group_key(
    row: &BTreeMap<String, Value>,
    spec: &FederatedAggregateMerge,
) -> Result<Vec<u8>, String> {
    let key_values = spec
        .group_key_columns
        .iter()
        .map(|column| {
            row.get(column)
                .cloned()
                .ok_or_else(|| format!("missing group key column `{column}`"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let wire_values = key_values
        .iter()
        .map(GqlWireValue::try_from_value)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    candid::encode_one(wire_values).map_err(|e| e.to_string())
}

fn merge_metric_value(
    existing: Option<&Value>,
    incoming: &Value,
    func: AggregateFunc,
) -> Result<Value, String> {
    match func {
        AggregateFunc::CountStar | AggregateFunc::Count | AggregateFunc::Sum => {
            merge_add_values(existing, incoming)
        }
        AggregateFunc::Min => merge_extreme_value(existing, incoming, true),
        AggregateFunc::Max => merge_extreme_value(existing, incoming, false),
        other => Err(format!(
            "unsupported federated aggregate merge func: {other:?}"
        )),
    }
}

fn merge_add_values(existing: Option<&Value>, incoming: &Value) -> Result<Value, String> {
    if incoming == &Value::Null {
        // A `NULL` partial means that shard contributed nothing to this group's metric - a grouped `SUM(x)` whose shard
        // holds the group's rows but every `x` is NULL. It is not an error: the other partials still decide the value, and
        // if every partial is NULL the group's metric is NULL, exactly as a single-shard execution would answer.
        return Ok(existing.cloned().unwrap_or(Value::Null));
    }
    let incoming_numeric = incoming
        .as_f64()
        .ok_or_else(|| format!("expected numeric aggregate value, got {incoming:?}"))?;
    match existing {
        None => Ok(clone_numeric_as_value(incoming, incoming_numeric)),
        Some(left) if left == &Value::Null => {
            Ok(clone_numeric_as_value(incoming, incoming_numeric))
        }
        Some(left) => {
            let left_numeric = left
                .as_f64()
                .ok_or_else(|| format!("expected numeric aggregate value, got {left:?}"))?;
            let sum = left_numeric + incoming_numeric;
            Ok(clone_numeric_as_value(left, sum))
        }
    }
}

fn clone_numeric_as_value(template: &Value, numeric: f64) -> Value {
    if numeric.fract() == 0.0 && template.is_integer_like() {
        Value::Int64(numeric as i64)
    } else {
        Value::Float64(numeric)
    }
}

fn merge_extreme_value(
    existing: Option<&Value>,
    incoming: &Value,
    pick_min: bool,
) -> Result<Value, String> {
    if incoming == &Value::Null {
        // Same rule as `merge_add_values`: a NULL partial contributes nothing, and an all-NULL group is NULL.
        return Ok(existing.cloned().unwrap_or(Value::Null));
    }
    let Some(left) = existing else {
        return Ok(incoming.clone());
    };
    if left == &Value::Null {
        return Ok(incoming.clone());
    }
    let ord = compare_values(left, incoming)
        .ok_or_else(|| format!("incomparable aggregate values: {left:?} vs {incoming:?}"))?;
    let pick_incoming = if pick_min {
        ord == std::cmp::Ordering::Greater
    } else {
        ord == std::cmp::Ordering::Less
    };
    Ok(if pick_incoming {
        incoming.clone()
    } else {
        left.clone()
    })
}

fn compare_output_rows(
    left: &BTreeMap<String, Value>,
    right: &BTreeMap<String, Value>,
    spec: &FederatedAggregateMerge,
) -> std::cmp::Ordering {
    for column in &spec.group_key_columns {
        let l = left.get(column);
        let r = right.get(column);
        match (l, r) {
            (Some(lv), Some(rv)) => {
                if let Some(ord) = compare_values(lv, rv)
                    && ord != std::cmp::Ordering::Equal
                {
                    return ord;
                }
            }
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (None, None) => {}
        }
    }
    std::cmp::Ordering::Equal
}

trait IntegerLikeValue {
    fn is_integer_like(&self) -> bool;
}

impl IntegerLikeValue for Value {
    fn is_integer_like(&self) -> bool {
        matches!(
            self,
            Value::Int8(_)
                | Value::Int16(_)
                | Value::Int32(_)
                | Value::Int64(_)
                | Value::Int128(_)
                | Value::Uint8(_)
                | Value::Uint16(_)
                | Value::Uint32(_)
                | Value::Uint64(_)
                | Value::Uint128(_)
        )
    }
}

#[cfg(test)]
mod tests {
    use gleaph_gql::ast::{AggregateFunc, Expr, ExprKind};
    use gleaph_gql_planner::plan::{AggregateSpec, PhysicalPlan, PlanOp, ProjectColumn, Str};

    use super::*;

    fn agg_count_star() -> Expr {
        Expr::new(ExprKind::Aggregate {
            func: AggregateFunc::CountStar,
            expr: None,
            expr2: None,
            distinct: false,
            order_by: None,
            filter: None,
        })
    }

    fn project_agg(expr: Expr, alias: &str) -> ProjectColumn {
        ProjectColumn {
            expr,
            alias: Some(Str::from(alias)),
        }
    }

    fn sample_aggregate_plan(group_by: Vec<Expr>) -> PhysicalPlan {
        PhysicalPlan::from_ops(vec![
            PlanOp::Aggregate {
                group_by: group_by.clone(),
                aggregates: vec![AggregateSpec {
                    func: AggregateFunc::CountStar,
                    expr: None,
                    expr2: None,
                    distinct: false,
                    filter: None,
                    order_by: None,
                    alias: None,
                }],
            },
            PlanOp::Project {
                columns: if group_by.is_empty() {
                    vec![project_agg(agg_count_star(), "cnt")]
                } else {
                    vec![
                        ProjectColumn {
                            expr: group_by[0].clone(),
                            alias: Some(Str::from("country")),
                        },
                        project_agg(agg_count_star(), "cnt"),
                    ]
                },
                distinct: false,
            },
        ])
    }

    fn rows_blob(rows: Vec<BTreeMap<String, Value>>) -> Vec<u8> {
        GqlWireRows::try_from_value_rows(&rows)
            .expect("wire rows")
            .encode_blob()
            .expect("encode")
    }

    fn int_row(columns: &[(&str, i64)]) -> BTreeMap<String, Value> {
        columns
            .iter()
            .map(|(k, v)| (k.to_string(), Value::Int64(*v)))
            .collect()
    }

    fn text_row(columns: &[(&str, &str)], metrics: &[(&str, i64)]) -> BTreeMap<String, Value> {
        let mut row = BTreeMap::new();
        for (k, v) in columns {
            row.insert(k.to_string(), Value::Text((*v).into()));
        }
        for (k, v) in metrics {
            row.insert(k.to_string(), Value::Int64(*v));
        }
        row
    }

    #[test]
    fn federated_merge_mode_detects_global_count_star() {
        let mode = federated_merge_mode_from_plans(&[sample_aggregate_plan(vec![])]);
        assert_eq!(
            mode,
            FederatedMergeMode::Aggregate(FederatedAggregateMerge {
                group_key_columns: vec![],
                aggregate_columns: vec![AggregateMergeColumn {
                    name: "cnt".into(),
                    func: AggregateFunc::CountStar,
                }],
                having: None,
            })
        );
    }

    #[test]
    fn federated_merge_mode_detects_grouped_count_star() {
        let country = Expr::var("n");
        let mode = federated_merge_mode_from_plans(&[sample_aggregate_plan(vec![country])]);
        assert_eq!(
            mode,
            FederatedMergeMode::Aggregate(FederatedAggregateMerge {
                group_key_columns: vec!["country".into()],
                aggregate_columns: vec![AggregateMergeColumn {
                    name: "cnt".into(),
                    func: AggregateFunc::CountStar,
                }],
                having: None,
            })
        );
    }

    #[test]
    fn merge_aggregate_blobs_sums_global_count_star() {
        let spec = FederatedAggregateMerge {
            group_key_columns: vec![],
            aggregate_columns: vec![AggregateMergeColumn {
                name: "cnt".into(),
                func: AggregateFunc::CountStar,
            }],
            having: None,
        };
        let left = rows_blob(vec![int_row(&[("cnt", 5)])]);
        let right = rows_blob(vec![int_row(&[("cnt", 3)])]);
        let merged = merge_aggregate_blobs(&left, &right, &spec).expect("merge");
        let decoded = GqlWireRows::decode_blob(&merged)
            .expect("decode")
            .try_into_value_rows()
            .expect("values");
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].get("cnt"), Some(&Value::Int64(8)));
    }

    fn null_metric_row(columns: &[(&str, &str)], metric: &str) -> BTreeMap<String, Value> {
        let mut row = text_row(columns, &[]);
        row.insert(metric.to_string(), Value::Null);
        row
    }

    fn sum_spec() -> FederatedAggregateMerge {
        FederatedAggregateMerge {
            group_key_columns: vec!["country".into()],
            aggregate_columns: vec![AggregateMergeColumn {
                name: "total".into(),
                func: AggregateFunc::Sum,
            }],
            having: None,
        }
    }

    /// A shard that holds a group's rows but whose values are all NULL returns a `NULL` partial.
    ///
    /// That is not a merge error: the other shards still decide the group's value, and the group is present only because a
    /// row exists. Previously the first `NULL` partial failed the whole merge (`aggregate merge on null`), so a grouped
    /// `SUM(x)` could not run at all when one shard's values were all NULL.
    #[test]
    fn a_null_partial_contributes_nothing_to_a_sum() {
        let left = rows_blob(vec![null_metric_row(&[("country", "US")], "total")]);
        let right = rows_blob(vec![text_row(&[("country", "US")], &[("total", 7)])]);
        let merged = merge_aggregate_blobs(&left, &right, &sum_spec()).expect("merge");
        let decoded = GqlWireRows::decode_blob(&merged)
            .expect("decode")
            .try_into_value_rows()
            .expect("values");
        assert_eq!(decoded.len(), 1, "one group");
        assert_eq!(decoded[0].get("total"), Some(&Value::Int64(7)));
    }

    /// When every partial for a group is `NULL`, the group's metric is `NULL` - the same answer a single-shard execution
    /// gives for a group whose values are all NULL, rather than an error.
    #[test]
    fn an_all_null_group_merges_to_null() {
        let left = rows_blob(vec![null_metric_row(&[("country", "UK")], "total")]);
        let right = rows_blob(vec![null_metric_row(&[("country", "UK")], "total")]);
        let merged = merge_aggregate_blobs(&left, &right, &sum_spec()).expect("merge");
        let decoded = GqlWireRows::decode_blob(&merged)
            .expect("decode")
            .try_into_value_rows()
            .expect("values");
        assert_eq!(
            decoded.len(),
            1,
            "the group exists; only its metric is unknown"
        );
        assert_eq!(decoded[0].get("total"), Some(&Value::Null));
    }

    /// The same rule for the extremes, which had the identical rejection.
    #[test]
    fn a_null_partial_contributes_nothing_to_min_and_max() {
        for (func, expected) in [(AggregateFunc::Min, 2i64), (AggregateFunc::Max, 9i64)] {
            let spec = FederatedAggregateMerge {
                group_key_columns: vec!["country".into()],
                aggregate_columns: vec![AggregateMergeColumn {
                    name: "m".into(),
                    func,
                }],
                having: None,
            };
            let left = rows_blob(vec![null_metric_row(&[("country", "US")], "m")]);
            let right = rows_blob(vec![
                text_row(&[("country", "US")], &[("m", 9)]),
                text_row(&[("country", "US")], &[("m", 2)]),
            ]);
            let merged = merge_aggregate_blobs(&left, &right, &spec).expect("merge");
            let decoded = GqlWireRows::decode_blob(&merged)
                .expect("decode")
                .try_into_value_rows()
                .expect("values");
            assert_eq!(decoded.len(), 1);
            assert_eq!(decoded[0].get("m"), Some(&Value::Int64(expected)));
        }
    }

    #[test]
    fn merge_aggregate_blobs_merges_grouped_count_star() {
        let spec = FederatedAggregateMerge {
            group_key_columns: vec!["country".into()],
            aggregate_columns: vec![AggregateMergeColumn {
                name: "cnt".into(),
                func: AggregateFunc::CountStar,
            }],
            having: None,
        };
        let left = rows_blob(vec![
            text_row(&[("country", "US")], &[("cnt", 2)]),
            text_row(&[("country", "UK")], &[("cnt", 1)]),
        ]);
        let right = rows_blob(vec![text_row(&[("country", "US")], &[("cnt", 1)])]);
        let merged = merge_aggregate_blobs(&left, &right, &spec).expect("merge");
        let decoded = GqlWireRows::decode_blob(&merged)
            .expect("decode")
            .try_into_value_rows()
            .expect("values");
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].get("country"), Some(&Value::Text("UK".into())));
        assert_eq!(decoded[0].get("cnt"), Some(&Value::Int64(1)));
        assert_eq!(decoded[1].get("country"), Some(&Value::Text("US".into())));
        assert_eq!(decoded[1].get("cnt"), Some(&Value::Int64(3)));
    }

    #[test]
    fn merge_aggregate_blobs_merges_min_and_max() {
        let spec = FederatedAggregateMerge {
            group_key_columns: vec![],
            aggregate_columns: vec![
                AggregateMergeColumn {
                    name: "min_v".into(),
                    func: AggregateFunc::Min,
                },
                AggregateMergeColumn {
                    name: "max_v".into(),
                    func: AggregateFunc::Max,
                },
            ],
            having: None,
        };
        let left = rows_blob(vec![int_row(&[("min_v", 4), ("max_v", 9)])]);
        let right = rows_blob(vec![int_row(&[("min_v", 2), ("max_v", 11)])]);
        let merged = merge_aggregate_blobs(&left, &right, &spec).expect("merge");
        let decoded = GqlWireRows::decode_blob(&merged)
            .expect("decode")
            .try_into_value_rows()
            .expect("values");
        assert_eq!(decoded[0].get("min_v"), Some(&Value::Int64(2)));
        assert_eq!(decoded[0].get("max_v"), Some(&Value::Int64(11)));
    }

    #[test]
    fn federated_merge_mode_extracts_having_filter() {
        let having = Expr::new(ExprKind::Compare {
            left: Box::new(Expr::var("cnt")),
            op: gleaph_gql::ast::CmpOp::Gt,
            right: Box::new(Expr::new(ExprKind::Literal(Value::Int64(1)))),
        });
        let country = Expr::var("n");
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::Aggregate {
                group_by: vec![country.clone()],
                aggregates: vec![AggregateSpec {
                    func: AggregateFunc::CountStar,
                    expr: None,
                    expr2: None,
                    distinct: false,
                    filter: None,
                    order_by: None,
                    alias: None,
                }],
            },
            PlanOp::Filter {
                condition: having.clone(),
            },
            PlanOp::Project {
                columns: vec![
                    ProjectColumn {
                        expr: country,
                        alias: Some(Str::from("country")),
                    },
                    project_agg(agg_count_star(), "cnt"),
                ],
                distinct: false,
            },
        ]);
        let mode = federated_merge_mode_from_plans(&[plan]);
        assert_eq!(
            mode,
            FederatedMergeMode::Aggregate(FederatedAggregateMerge {
                group_key_columns: vec!["country".into()],
                aggregate_columns: vec![AggregateMergeColumn {
                    name: "cnt".into(),
                    func: AggregateFunc::CountStar,
                }],
                having: Some(having),
            })
        );
    }

    #[test]
    fn strip_post_aggregate_having_removes_filter_after_aggregate() {
        let having = Expr::new(ExprKind::Compare {
            left: Box::new(Expr::var("cnt")),
            op: gleaph_gql::ast::CmpOp::Gt,
            right: Box::new(Expr::new(ExprKind::Literal(Value::Int64(1)))),
        });
        let mut plan = PhysicalPlan::from_ops(vec![
            PlanOp::Aggregate {
                group_by: vec![],
                aggregates: vec![AggregateSpec {
                    func: AggregateFunc::CountStar,
                    expr: None,
                    expr2: None,
                    distinct: false,
                    filter: None,
                    order_by: None,
                    alias: None,
                }],
            },
            PlanOp::Filter { condition: having },
            PlanOp::Project {
                columns: vec![project_agg(agg_count_star(), "cnt")],
                distinct: false,
            },
        ]);
        assert!(strip_post_aggregate_having(&mut plan));
        let idx_fil = plan
            .ops()
            .iter()
            .position(|op| matches!(op, PlanOp::Filter { .. }));
        assert!(idx_fil.is_none());
        let idx_agg = plan
            .ops()
            .iter()
            .position(|op| matches!(op, PlanOp::Aggregate { .. }))
            .expect("aggregate");
        let idx_proj = plan
            .ops()
            .iter()
            .position(|op| matches!(op, PlanOp::Project { .. }))
            .expect("project");
        assert_eq!(idx_proj, idx_agg + 1);
    }

    #[test]
    fn federated_dispatch_plan_blob_strips_having_and_decodes() {
        use gleaph_gql_planner::wire::decode_plan_bundle;

        let having = Expr::new(ExprKind::Compare {
            left: Box::new(Expr::var("cnt")),
            op: gleaph_gql::ast::CmpOp::Gt,
            right: Box::new(Expr::new(ExprKind::Literal(Value::Int64(1)))),
        });
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::Aggregate {
                group_by: vec![],
                aggregates: vec![AggregateSpec {
                    func: AggregateFunc::CountStar,
                    expr: None,
                    expr2: None,
                    distinct: false,
                    filter: None,
                    order_by: None,
                    alias: None,
                }],
            },
            PlanOp::Filter {
                condition: having.clone(),
            },
            PlanOp::Project {
                columns: vec![project_agg(agg_count_star(), "cnt")],
                distinct: false,
            },
        ]);
        let original_blob = encode_block_plans(std::slice::from_ref(&plan), false).expect("encode");
        let dispatch =
            federated_dispatch_plan_blob(2, &original_blob, std::slice::from_ref(&plan), false)
                .expect("dispatch");
        assert_ne!(dispatch, original_blob);
        let (_, decoded) = decode_plan_bundle(&dispatch).expect("decode dispatch blob");
        assert_eq!(decoded.len(), 1);
        assert!(
            !decoded[0]
                .ops()
                .iter()
                .any(|op| matches!(op, PlanOp::Filter { .. }))
        );
    }

    #[test]
    fn federated_dispatch_plan_blob_preserves_original_for_single_shard() {
        let plan = sample_aggregate_plan(vec![]);
        let blob = encode_block_plans(std::slice::from_ref(&plan), false).expect("encode");
        let dispatch = federated_dispatch_plan_blob(1, &blob, std::slice::from_ref(&plan), false)
            .expect("dispatch");
        assert_eq!(dispatch, blob);
    }

    #[test]
    fn avg_aggregate_falls_back_to_union_mode() {
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::Aggregate {
                group_by: vec![],
                aggregates: vec![AggregateSpec {
                    func: AggregateFunc::Avg,
                    expr: Some(Expr::var("n")),
                    expr2: None,
                    distinct: false,
                    filter: None,
                    order_by: None,
                    alias: None,
                }],
            },
            PlanOp::Project {
                columns: vec![project_agg(
                    Expr::new(ExprKind::Aggregate {
                        func: AggregateFunc::Avg,
                        expr: Some(Box::new(Expr::var("n"))),
                        expr2: None,
                        distinct: false,
                        order_by: None,
                        filter: None,
                    }),
                    "avg_v",
                )],
                distinct: false,
            },
        ]);
        assert_eq!(
            federated_merge_mode_from_plans(&[plan]),
            FederatedMergeMode::UnionRows
        );
    }
}
