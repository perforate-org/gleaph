//! Cross-shard aggregate merge for federated `PlanOp::Aggregate` queries.
//!
//! When each graph shard returns partial aggregate rows, the router merges by GROUP BY key and
//! re-applies commutative aggregate functions (COUNT/COUNT(*)/SUM/MIN/MAX). Which plans merge this
//! way, and how the rest is finished, is the Router's finish (ADR 0169).

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};

use gleaph_gql_ic::GqlWireRows;
use leaph_gql::ast::{AggregateFunc, Expr};
use leaph_gql::value::cmp::compare_values;
use leaph_gql::{GroupKey, Value};
use leaph_gql_eval::aggregate::{Accumulator, AggregateError, Duplicates, Operands};

/// How partial shard results should be merged on the router.
#[derive(Clone, Debug, PartialEq)]
pub enum FederatedMergeMode {
    /// Independent fragments: concatenate row batches and sum per-shard row counts.
    UnionRows,
    /// Partial aggregates: group by key columns and merge metric columns.
    Aggregate(FederatedAggregateMerge),
    /// Rows only one shard may answer: an aggregate that does not merge across shards
    /// (ADR 0169). A second shard's rows are refused rather than listed beside the first's.
    OneShard,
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
    let mut groups = HashMap::new();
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
    groups: &mut HashMap<Vec<GroupKey>, MergedAggregateGroup>,
    row: &BTreeMap<String, Value>,
    spec: &FederatedAggregateMerge,
) -> Result<(), String> {
    let entry = match groups.entry(group_key(row, spec)?) {
        Entry::Occupied(group) => group.into_mut(),
        Entry::Vacant(place) => place.insert(MergedAggregateGroup::new(spec, row)?),
    };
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

fn group_key(
    row: &BTreeMap<String, Value>,
    spec: &FederatedAggregateMerge,
) -> Result<Vec<GroupKey>, String> {
    spec.group_key_columns
        .iter()
        .map(|column| {
            row.get(column)
                .cloned()
                .map(GroupKey::from)
                .ok_or_else(|| format!("missing group key column `{column}`"))
        })
        .collect()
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

/// The sum of two shards' sums, as exact as one shard's.
fn merge_add_values(existing: Option<&Value>, incoming: &Value) -> Result<Value, String> {
    // A `NULL` partial means that shard contributed nothing to this group's metric - a grouped `SUM(x)` whose shard
    // holds the group's rows but every `x` is NULL. It is not an error: the other partials still decide the value, and
    // if every partial is NULL the group's metric is NULL, exactly as a single-shard execution would answer.
    let mut sum = Accumulator::new(AggregateFunc::Sum, Duplicates::Keep, Vec::new())
        .map_err(|error| error.to_string())?;
    for partial in existing.into_iter().chain([incoming]) {
        sum.update(&Partial(partial))
            .map_err(|error| error.to_string())?;
    }
    sum.finish().map_err(|error| error.to_string())
}

/// One shard's sum, as the sum of all shards reads it.
struct Partial<'a>(&'a Value);

impl Operands for Partial<'_> {
    type Error = AggregateError;

    fn value(&self) -> Result<Value, AggregateError> {
        Ok(self.0.clone())
    }

    fn fraction(&self) -> Result<Value, AggregateError> {
        Ok(Value::Null)
    }

    fn sort_keys(&self) -> Result<Vec<Value>, AggregateError> {
        Ok(Vec::new())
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

#[cfg(test)]
mod tests {
    use leaph_gql::ast::{AggregateFunc, Expr, ExprKind};
    use leaph_gql_planner::plan::{AggregateSpec, PhysicalPlan, PlanOp, ProjectColumn, Str};

    use super::*;
    use crate::federation::finish::plain_aggregate_merge;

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
        let mode = plain_aggregate_merge(&[sample_aggregate_plan(vec![])])
            .map(FederatedMergeMode::Aggregate);
        assert_eq!(
            mode,
            Some(FederatedMergeMode::Aggregate(FederatedAggregateMerge {
                group_key_columns: vec![],
                aggregate_columns: vec![AggregateMergeColumn {
                    name: "cnt".into(),
                    func: AggregateFunc::CountStar,
                }],
                having: None,
            }))
        );
    }

    #[test]
    fn federated_merge_mode_detects_grouped_count_star() {
        let country = Expr::var("n");
        let mode = plain_aggregate_merge(&[sample_aggregate_plan(vec![country])])
            .map(FederatedMergeMode::Aggregate);
        assert_eq!(
            mode,
            Some(FederatedMergeMode::Aggregate(FederatedAggregateMerge {
                group_key_columns: vec!["country".into()],
                aggregate_columns: vec![AggregateMergeColumn {
                    name: "cnt".into(),
                    func: AggregateFunc::CountStar,
                }],
                having: None,
            }))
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
    fn sums_of_shards_are_exact_and_group_by_the_rule_of_equality() {
        let row = |key: Value, total: Value| {
            BTreeMap::from([("country".to_owned(), key), ("total".to_owned(), total)])
        };
        let decimal = |text: &str| Value::Decimal(text.parse().expect("decimal"));
        let big = 9_007_199_254_740_993_i64;
        let left = rows_blob(vec![
            row(Value::Int64(5), decimal("12345678901234567890.1")),
            row(Value::Int64(6), Value::Int64(big)),
        ]);
        let right = rows_blob(vec![
            row(Value::Float64(5.0), decimal("0.2")),
            row(Value::Int64(6), Value::Int64(1)),
        ]);
        let merged = merge_aggregate_blobs(&left, &right, &sum_spec()).expect("merge");
        let decoded = GqlWireRows::decode_blob(&merged)
            .expect("decode")
            .try_into_value_rows()
            .expect("values");
        let totals: Vec<_> = decoded.iter().map(|row| row["total"].clone()).collect();
        assert_eq!(
            totals,
            [decimal("12345678901234567890.3"), Value::Int64(big + 1)]
        );
    }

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
            op: leaph_gql::ast::CmpOp::Gt,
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
        let mode = plain_aggregate_merge(&[plan]).map(FederatedMergeMode::Aggregate);
        assert_eq!(
            mode,
            Some(FederatedMergeMode::Aggregate(FederatedAggregateMerge {
                group_key_columns: vec!["country".into()],
                aggregate_columns: vec![AggregateMergeColumn {
                    name: "cnt".into(),
                    func: AggregateFunc::CountStar,
                }],
                having: Some(having),
            }))
        );
    }
}
