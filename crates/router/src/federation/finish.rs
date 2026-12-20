//! A read across shards finishes on the Router (ADR 0169).
//!
//! Each shard answers its own part of a read, so whatever needs every row (an aggregate, `ORDER BY`,
//! `LIMIT`/`OFFSET`, `DISTINCT`) is wrong if it only runs on each shard. The Router rewrites the
//! plan each shard runs so that its rows can still be finished: a shard keeps the first
//! `offset + count` rows instead of skipping any, returns the sort keys it does not project as
//! hidden columns, and leaves an aggregate's grouping order and window to the Router, splitting
//! `avg` into `sum` and `count`. The Router merges the rows and finishes them in the order the
//! plan would have: averages, `HAVING`, `DISTINCT`, `ORDER BY`, the window, then it drops the
//! hidden columns.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use gleaph_gql_ic::{GqlWireRow, GqlWireRows, GqlWireValue};
use gleaph_gql_integration::column_name::project_column_name;
use gleaph_gql_integration::sort_order::compare_sort_values;
use gleaph_graph_kernel::plan_exec::ExecutePlanResult;
use leaph_gql::Value;
use leaph_gql::ast::{
    AggregateFunc, BinaryOp, Expr, ExprKind, NullOrder, OrderByClause, SortDirection, SortItem,
};
use leaph_gql::numeric_ops::eval_binary_numeric;
use leaph_gql::token::Span;
use leaph_gql_planner::expr_children::for_each_immediate_child_expr;
use leaph_gql_planner::plan::{AggregateSpec, KeyOrder, PhysicalPlan, PlanOp, ProjectColumn};

use super::aggregate_merge::{AggregateMergeColumn, FederatedAggregateMerge, FederatedMergeMode};
use super::having_filter::row_passes_having;
use crate::state::RouterError;

const HIDDEN: &str = "__gleaph_finish_";

/// How a read over several shards merges and finishes its shards' rows.
#[derive(Debug)]
pub struct FederatedRead {
    pub merge_mode: FederatedMergeMode,
    /// What the Router does to the merged rows; `None` when a union is the answer. Boxed: it is
    /// held across the dispatch's awaits.
    pub finish: Option<Box<Finish>>,
    /// The plans each shard runs, when they differ from the request's.
    pub dispatch_plans: Option<Vec<PhysicalPlan>>,
}

/// What the Router does to the merged rows of a read across shards.
#[derive(Clone, Debug, PartialEq)]
pub struct Finish {
    averages: Vec<Average>,
    having: Option<Having>,
    distinct: Distinct,
    order: Vec<OrderKey>,
    window: Window,
    hidden: BTreeSet<String>,
}

/// An `avg` column the shards answer as a hidden `sum` and `count`.
#[derive(Clone, Debug, PartialEq)]
struct Average {
    column: String,
    sum: String,
    count: String,
}

/// A post-aggregate `HAVING`, with the columns that hold the aggregates it reads.
#[derive(Clone, Debug, PartialEq)]
struct Having {
    condition: Expr,
    aggregates: Vec<(Expr, String)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Distinct {
    All,
    Distinct,
}

#[derive(Clone, Debug, PartialEq)]
struct OrderKey {
    column: String,
    direction: Option<SortDirection>,
    null_order: Option<NullOrder>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Window {
    offset: u64,
    count: Option<u64>,
}

impl Window {
    const ALL: Self = Self {
        offset: 0,
        count: None,
    };

    /// How many leading rows a shard keeps: the window's end.
    fn end(self) -> Option<u64> {
        self.count.map(|count| count.saturating_add(self.offset))
    }
}

/// The ops a read ends with, from its last aggregate (if any) on.
struct Tail<'p> {
    /// Index of the first op of the tail.
    start: usize,
    aggregate: Option<(&'p [Expr], &'p [AggregateSpec])>,
    having: Option<&'p Expr>,
    order: Option<Cow<'p, OrderByClause>>,
    window: Window,
    columns: &'p [ProjectColumn],
    distinct: Distinct,
}

/// How a read over a graph of `shard_count` shards merges and finishes its shards' rows.
///
/// # Errors
///
/// Returns [`RouterError::NotImplemented`] for a read whose finish the Router cannot do, rather
/// than answer with each shard's own finish, and [`RouterError::InvalidArgument`] for a `LIMIT`
/// or `OFFSET` that is not a non-negative integer.
pub fn federated_read(
    shard_count: usize,
    plans: &[PhysicalPlan],
    params: &BTreeMap<String, Value>,
) -> Result<FederatedRead, RouterError> {
    let unchanged = |merge_mode| FederatedRead {
        merge_mode,
        finish: None,
        dispatch_plans: None,
    };
    let (Some(plan), true) = (plans.last(), shard_count > 1) else {
        return Ok(unchanged(FederatedMergeMode::UnionRows));
    };
    let Some(tail) = tail(plan.ops(), params)? else {
        return Ok(unchanged(FederatedMergeMode::UnionRows));
    };
    let finished = match tail.aggregate {
        Some(aggregate) => finish_aggregate(plan, &tail, aggregate)?,
        None => finish_rows(plan, &tail)?,
    };
    let Some((merge_mode, finish, rewritten)) = finished else {
        return Ok(unchanged(FederatedMergeMode::OneShard));
    };
    let mut dispatch_plans = plans.to_vec();
    if let Some(last) = dispatch_plans.last_mut() {
        *last = rewritten;
    }
    Ok(FederatedRead {
        merge_mode,
        finish: Some(Box::new(finish)),
        dispatch_plans: Some(dispatch_plans),
    })
}

/// The merge of an aggregate the shards answer whole, with nothing to finish but its `HAVING`:
/// no order, window or `DISTINCT`, no `avg` split and every grouping key projected. This is the
/// shape the Router can answer from its indexes alone.
pub fn plain_aggregate_merge(plans: &[PhysicalPlan]) -> Option<FederatedAggregateMerge> {
    let plan = plans.last()?;
    let tail = tail(plan.ops(), &BTreeMap::new()).ok()??;
    let aggregate = tail.aggregate?;
    let (FederatedMergeMode::Aggregate(spec), finish, _) =
        finish_aggregate(plan, &tail, aggregate).ok()??
    else {
        return None;
    };
    let plain = finish.averages.is_empty()
        && finish.hidden.is_empty()
        && finish.order.is_empty()
        && finish.window == Window::ALL
        && finish.distinct == Distinct::All;
    plain.then(|| FederatedAggregateMerge {
        having: tail.having.cloned(),
        ..spec
    })
}

/// The tail of `ops` when it needs the Router to finish it; `None` when a union of the shards'
/// rows is already the answer.
fn tail<'p>(
    ops: &'p [PlanOp],
    params: &BTreeMap<String, Value>,
) -> Result<Option<Tail<'p>>, RouterError> {
    let mut at = ops.len();
    let mut window = None;
    if let Some(PlanOp::Limit { count, offset }) = at.checked_sub(1).and_then(|i| ops.get(i)) {
        window = Some(window_of(count.as_ref(), offset.as_ref(), params)?);
        at -= 1;
    }
    let Some(PlanOp::Project { columns, distinct }) = at.checked_sub(1).and_then(|i| ops.get(i))
    else {
        return Ok(None);
    };
    at -= 1;
    let mut order = None;
    while let Some(op) = at.checked_sub(1).and_then(|i| ops.get(i)) {
        match op {
            PlanOp::Sort { order_by } if order.is_none() => order = Some(Cow::Borrowed(order_by)),
            PlanOp::TopK {
                order_by,
                k,
                offset,
            } if order.is_none() && window.is_none() => {
                order = Some(Cow::Borrowed(order_by));
                window = Some(window_of(Some(k), offset.as_ref(), params)?);
            }
            PlanOp::Limit { count, offset } if window.is_none() => {
                window = Some(window_of(count.as_ref(), offset.as_ref(), params)?);
            }
            _ => break,
        }
        at -= 1;
    }
    let mut having = None;
    let mut aggregate = None;
    if let Some(PlanOp::Filter { condition }) = at.checked_sub(1).and_then(|i| ops.get(i))
        && let Some(PlanOp::Aggregate { .. }) = at.checked_sub(2).and_then(|i| ops.get(i))
    {
        having = Some(condition);
        at -= 1;
    }
    if let Some(PlanOp::Aggregate {
        group_by,
        aggregates,
    }) = at.checked_sub(1).and_then(|i| ops.get(i))
    {
        aggregate = Some((group_by.as_slice(), aggregates.as_slice()));
        at -= 1;
    }
    if order.is_none() && aggregate.is_none() {
        order = index_order(ops).map(Cow::Owned);
    }
    let distinct = if *distinct {
        Distinct::Distinct
    } else {
        Distinct::All
    };
    if aggregate.is_none() && order.is_none() && window.is_none() && distinct == Distinct::All {
        return Ok(None);
    }
    Ok(Some(Tail {
        start: at,
        aggregate,
        having,
        order,
        window: window.unwrap_or(Window::ALL),
        columns,
        distinct,
    }))
}

/// The order a read delivers its rows in without a `Sort`: the planner drops the `Sort` of an
/// unlimited `ORDER BY` its leading index scan already delivers in, so each shard's rows arrive
/// sorted but the shards' rows together do not.
fn index_order(ops: &[PlanOp]) -> Option<OrderByClause> {
    let Some(PlanOp::IndexScan {
        variable,
        ordered_by_sort: Some(delivery),
        ..
    }) = ops.first()
    else {
        return None;
    };
    Some(OrderByClause {
        span: Span::DUMMY,
        items: vec![SortItem {
            span: Span::DUMMY,
            expr: Expr::new(ExprKind::PropertyAccess {
                expr: Box::new(Expr::var(variable.as_ref())),
                property: delivery.property.to_string(),
            }),
            direction: match delivery.order {
                KeyOrder::Ascending => None,
                KeyOrder::Descending => Some(SortDirection::Desc),
            },
            null_order: None,
        }],
    })
}

fn window_of(
    count: Option<&Expr>,
    offset: Option<&Expr>,
    params: &BTreeMap<String, Value>,
) -> Result<Window, RouterError> {
    Ok(Window {
        offset: offset
            .map(|expr| row_count(expr, params))
            .transpose()?
            .unwrap_or(0),
        count: count.map(|expr| row_count(expr, params)).transpose()?,
    })
}

fn row_count(expr: &Expr, params: &BTreeMap<String, Value>) -> Result<u64, RouterError> {
    let value = match &expr.kind {
        ExprKind::Literal(value) => value,
        ExprKind::Parameter(name) => params.get(name).ok_or_else(|| {
            RouterError::InvalidArgument(format!("missing query parameter `{name}`"))
        })?,
        _ => {
            return Err(RouterError::NotImplemented(
                "LIMIT and OFFSET on a graph of several shards take a literal or a parameter"
                    .into(),
            ));
        }
    };
    value
        .as_i128()
        .and_then(|count| u64::try_from(count).ok())
        .ok_or_else(|| {
            RouterError::InvalidArgument(format!(
                "LIMIT and OFFSET take a non-negative integer, got {value:?}"
            ))
        })
}

/// The projected column that answers `expr`: one projecting it, or the one `expr` names.
fn projected(columns: &[ProjectColumn], expr: &Expr) -> Option<String> {
    columns.iter().find_map(|column| {
        let name = project_column_name(column);
        let names = matches!(&expr.kind, ExprKind::Variable(variable) if *variable == name);
        (column.expr == *expr || names).then_some(name)
    })
}

fn hidden_column(kind: &str, index: usize) -> String {
    format!("{HIDDEN}{kind}_{index}")
}

fn literal(count: u64) -> Expr {
    Expr::new(ExprKind::Literal(Value::Int64(
        i64::try_from(count).unwrap_or(i64::MAX),
    )))
}

/// A read without an aggregate: each shard keeps the window's first rows and projects the sort
/// keys; the Router merges the rows by union.
fn finish_rows(
    plan: &PhysicalPlan,
    tail: &Tail<'_>,
) -> Result<Option<(FederatedMergeMode, Finish, PhysicalPlan)>, RouterError> {
    let mut columns = tail.columns.to_vec();
    let mut hidden = BTreeSet::new();
    let mut order = Vec::new();
    for (index, item) in tail
        .order
        .as_deref()
        .map_or(&[][..], |order| &order.items)
        .iter()
        .enumerate()
    {
        let column = match projected(tail.columns, &item.expr) {
            Some(column) => column,
            None if tail.distinct == Distinct::Distinct => {
                return Err(RouterError::NotImplemented(
                    "ORDER BY of RETURN DISTINCT on a graph of several shards sorts by returned columns"
                        .into(),
                ));
            }
            None => {
                let column = hidden_column("order", index);
                columns.push(ProjectColumn {
                    expr: item.expr.clone(),
                    alias: Some(column.as_str().into()),
                });
                hidden.insert(column.clone());
                column
            }
        };
        order.push(OrderKey {
            column,
            direction: item.direction,
            null_order: item.null_order,
        });
    }
    let end = tail.window.end();
    let mut ops = Vec::with_capacity(plan.ops().len());
    for op in plan.ops() {
        match op {
            PlanOp::TopK { order_by, .. } => match end {
                Some(end) => ops.push(PlanOp::TopK {
                    order_by: order_by.clone(),
                    k: literal(end),
                    offset: None,
                }),
                None => ops.push(PlanOp::Sort {
                    order_by: order_by.clone(),
                }),
            },
            PlanOp::Limit { .. } => {
                if let Some(end) = end {
                    ops.push(PlanOp::Limit {
                        count: Some(literal(end)),
                        offset: None,
                    });
                }
            }
            PlanOp::Project { distinct, .. } => ops.push(PlanOp::Project {
                columns: columns.clone(),
                distinct: *distinct,
            }),
            other => ops.push(other.clone()),
        }
    }
    let mut rewritten = plan.clone();
    *rewritten.ops_mut() = ops;
    Ok(Some((
        FederatedMergeMode::UnionRows,
        Finish {
            averages: Vec::new(),
            having: None,
            distinct: tail.distinct,
            order,
            window: tail.window,
            hidden,
        },
        rewritten,
    )))
}

/// A read with an aggregate: each shard answers partial groups, keyed by every grouping value
/// (hidden when not projected), with `avg` split into `sum` and `count`; the Router merges the
/// groups and finishes them. `None` when an aggregate does not merge across shards.
fn finish_aggregate(
    plan: &PhysicalPlan,
    tail: &Tail<'_>,
    (group_by, specs): (&[Expr], &[AggregateSpec]),
) -> Result<Option<(FederatedMergeMode, Finish, PhysicalPlan)>, RouterError> {
    let mut columns = Vec::with_capacity(tail.columns.len());
    let mut group_key_columns = Vec::new();
    let mut aggregate_columns = Vec::new();
    let mut averages = Vec::new();
    let mut named = Vec::new();
    let mut specs = specs.to_vec();
    let mut hidden = BTreeSet::new();
    let mut partial = |func,
                       expr: &Expr,
                       column: String,
                       (columns, aggregate_columns): (
        &mut Vec<ProjectColumn>,
        &mut Vec<AggregateMergeColumn>,
    )| {
        let mut sum = expr.clone();
        if let ExprKind::Aggregate { func: f, .. } = &mut sum.kind {
            *f = func;
        }
        if let Some(spec) = spec_of(&sum)
            && !specs.iter().any(|known| same_aggregate(known, &spec))
        {
            specs.push(spec);
        }
        columns.push(ProjectColumn {
            expr: sum.clone(),
            alias: Some(column.as_str().into()),
        });
        aggregate_columns.push(AggregateMergeColumn {
            name: column.clone(),
            func,
        });
        column
    };
    for (index, column) in tail.columns.iter().enumerate() {
        let name = project_column_name(column);
        match mergeable(&column.expr) {
            Merge::Key => {
                group_key_columns.push(name);
                columns.push(column.clone());
            }
            Merge::As(func) => {
                named.push((column.expr.clone(), name.clone()));
                aggregate_columns.push(AggregateMergeColumn { name, func });
                columns.push(column.clone());
            }
            Merge::Average => {
                let sum = partial(
                    AggregateFunc::Sum,
                    &column.expr,
                    hidden_column("sum", index),
                    (&mut columns, &mut aggregate_columns),
                );
                let count = partial(
                    AggregateFunc::Count,
                    &column.expr,
                    hidden_column("count", index),
                    (&mut columns, &mut aggregate_columns),
                );
                hidden.insert(sum.clone());
                hidden.insert(count.clone());
                named.push((column.expr.clone(), name.clone()));
                averages.push(Average {
                    column: name,
                    sum,
                    count,
                });
            }
            Merge::No => return Ok(None),
        }
    }
    for (index, key) in group_by.iter().enumerate() {
        if projected(tail.columns, key).is_none() {
            let column = hidden_column("group", index);
            columns.push(ProjectColumn {
                expr: key.clone(),
                alias: Some(column.as_str().into()),
            });
            group_key_columns.push(column.clone());
            hidden.insert(column);
        }
    }
    let having = match tail.having {
        Some(condition) => {
            let mut aggregates = Vec::new();
            for (index, expr) in aggregates_in(condition).into_iter().enumerate() {
                if let Some((_, column)) = named.iter().find(|(named, _)| *named == expr) {
                    aggregates.push((expr, column.clone()));
                    continue;
                }
                let func = match mergeable(&expr) {
                    Merge::As(func) => func,
                    _ => return Ok(None),
                };
                let column = partial(
                    func,
                    &expr,
                    hidden_column("having", index),
                    (&mut columns, &mut aggregate_columns),
                );
                hidden.insert(column.clone());
                aggregates.push((expr, column));
            }
            Some(Having {
                condition: condition.clone(),
                aggregates,
            })
        }
        None => None,
    };
    let mut order = Vec::new();
    for item in tail.order.as_deref().map_or(&[][..], |order| &order.items) {
        let column = projected(tail.columns, &item.expr)
            .or_else(|| {
                let index = group_by.iter().position(|key| *key == item.expr)?;
                Some(hidden_column("group", index)).filter(|column| hidden.contains(column))
            })
            .ok_or_else(|| {
                RouterError::NotImplemented(
                    "ORDER BY of an aggregate on a graph of several shards sorts by returned columns or grouping keys"
                        .into(),
                )
            })?;
        order.push(OrderKey {
            column,
            direction: item.direction,
            null_order: item.null_order,
        });
    }
    let mut ops: Vec<PlanOp> = plan.ops().get(..tail.start).unwrap_or_default().to_vec();
    ops.push(PlanOp::Aggregate {
        group_by: group_by.to_vec(),
        aggregates: specs,
    });
    ops.push(PlanOp::Project {
        columns,
        distinct: false,
    });
    let mut rewritten = plan.clone();
    *rewritten.ops_mut() = ops;
    Ok(Some((
        FederatedMergeMode::Aggregate(FederatedAggregateMerge {
            group_key_columns,
            aggregate_columns,
            having: None,
        }),
        Finish {
            averages,
            having,
            distinct: tail.distinct,
            order,
            window: tail.window,
            hidden,
        },
        rewritten,
    )))
}

/// How a projected column of an aggregate merges across shards.
enum Merge {
    /// It holds no aggregate: part of the group's key.
    Key,
    /// A bare aggregate that merges by the same function's partials.
    As(AggregateFunc),
    /// A bare `avg`, merged from a `sum` and a `count`.
    Average,
    /// Anything else: an aggregate inside an expression, or one that does not merge.
    No,
}

fn mergeable(expr: &Expr) -> Merge {
    let ExprKind::Aggregate {
        func,
        distinct,
        expr2,
        order_by,
        filter,
        ..
    } = &expr.kind
    else {
        return if aggregates_in(expr).is_empty() {
            Merge::Key
        } else {
            Merge::No
        };
    };
    if *distinct || expr2.is_some() || order_by.is_some() || filter.is_some() {
        return Merge::No;
    }
    match func {
        AggregateFunc::CountStar
        | AggregateFunc::Count
        | AggregateFunc::Sum
        | AggregateFunc::Min
        | AggregateFunc::Max => Merge::As(*func),
        AggregateFunc::Avg => Merge::Average,
        _ => Merge::No,
    }
}

/// The aggregate expressions `expr` holds.
fn aggregates_in(expr: &Expr) -> Vec<Expr> {
    fn collect(expr: &Expr, found: &mut Vec<Expr>) {
        if matches!(expr.kind, ExprKind::Aggregate { .. }) {
            if !found.contains(expr) {
                found.push(expr.clone());
            }
            return;
        }
        for_each_immediate_child_expr(expr, |child| collect(child, found));
    }
    let mut found = Vec::new();
    collect(expr, &mut found);
    found
}

fn spec_of(expr: &Expr) -> Option<AggregateSpec> {
    let ExprKind::Aggregate {
        func,
        expr: inner,
        distinct,
        expr2,
        order_by,
        filter,
    } = &expr.kind
    else {
        return None;
    };
    Some(AggregateSpec {
        func: *func,
        expr: inner.as_deref().cloned(),
        expr2: expr2.as_deref().cloned(),
        distinct: *distinct,
        filter: filter.as_deref().cloned(),
        order_by: order_by.clone(),
        alias: None,
    })
}

/// Whether two aggregate specs compute the same thing, whatever their aliases.
fn same_aggregate(left: &AggregateSpec, right: &AggregateSpec) -> bool {
    AggregateSpec {
        alias: None,
        ..left.clone()
    } == AggregateSpec {
        alias: None,
        ..right.clone()
    }
}

impl Finish {
    /// Finish the merged rows of `result`.
    ///
    /// # Errors
    ///
    /// Returns the message of a row that does not decode, a `HAVING` that does not evaluate, or
    /// sort keys that do not compare.
    pub fn apply(
        &self,
        result: &mut ExecutePlanResult,
        params: &BTreeMap<String, Value>,
    ) -> Result<(), String> {
        // A query's merged rows carry a blob even when no row survives, as a shard's do; the
        // finish keeps that blob and only changes the rows inside it.
        let Some(blob) = result.rows_blob.take() else {
            return Ok(());
        };
        let mut rows = GqlWireRows::decode_blob(&blob)
            .map_err(|error| error.to_string())?
            .rows;
        for row in &mut rows {
            for average in &self.averages {
                average.settle(row)?;
            }
        }
        if let Some(having) = &self.having {
            let mut kept = Vec::with_capacity(rows.len());
            for row in rows {
                let values = row
                    .clone()
                    .try_into_value_row()
                    .map_err(|e| e.to_string())?;
                if row_passes_having(&values, &having.condition, &having.aggregates, params)? {
                    kept.push(row);
                }
            }
            rows = kept;
        }
        if self.distinct == Distinct::Distinct {
            let mut seen = BTreeSet::new();
            let mut kept = Vec::with_capacity(rows.len());
            for row in rows {
                if seen.insert(self.visible_key(&row)?) {
                    kept.push(row);
                }
            }
            rows = kept;
        }
        if !self.order.is_empty() {
            rows = self.sorted(rows)?;
        }
        let offset = usize::try_from(self.window.offset).unwrap_or(usize::MAX);
        let count = self.window.count.map_or(usize::MAX, |count| {
            usize::try_from(count).unwrap_or(usize::MAX)
        });
        let mut rows: Vec<GqlWireRow> = rows.into_iter().skip(offset).take(count).collect();
        for row in &mut rows {
            row.columns.retain(|(name, _)| !self.hidden.contains(name));
        }
        result.row_count = rows.len() as u64;
        result.rows_blob = Some(
            GqlWireRows { rows }
                .encode_blob()
                .map_err(|error| error.to_string())?,
        );
        Ok(())
    }

    fn visible_key(&self, row: &GqlWireRow) -> Result<Vec<u8>, String> {
        let visible: Vec<&(String, GqlWireValue)> = row
            .columns
            .iter()
            .filter(|(name, _)| !self.hidden.contains(name))
            .collect();
        candid::encode_one(visible).map_err(|error| error.to_string())
    }

    fn sorted(&self, rows: Vec<GqlWireRow>) -> Result<Vec<GqlWireRow>, String> {
        let mut keyed = Vec::with_capacity(rows.len());
        for row in rows {
            let keys = self
                .order
                .iter()
                .map(|key| {
                    column(&row, &key.column)
                        .map(GqlWireValue::try_into_gql_value_ref)
                        .transpose()
                        .map(|value| value.unwrap_or(Value::Null))
                        .map_err(|error| error.to_string())
                })
                .collect::<Result<Vec<Value>, String>>()?;
            keyed.push((keys, row));
        }
        let mut failure = None;
        keyed.sort_by(|(left, _), (right, _)| {
            for ((left, right), key) in left.iter().zip(right).zip(&self.order) {
                match compare_sort_values(left, right, key.direction, key.null_order) {
                    Ok(std::cmp::Ordering::Equal) => {}
                    Ok(ordering) => return ordering,
                    Err(incomparable) => {
                        failure.get_or_insert(incomparable);
                        return std::cmp::Ordering::Equal;
                    }
                }
            }
            std::cmp::Ordering::Equal
        });
        if let Some(incomparable) = failure {
            return Err(format!(
                "ORDER BY cannot compare {:?} with {:?}",
                incomparable.left, incomparable.right
            ));
        }
        Ok(keyed.into_iter().map(|(_, row)| row).collect())
    }
}

fn column<'r>(row: &'r GqlWireRow, name: &str) -> Option<&'r GqlWireValue> {
    row.columns
        .iter()
        .find_map(|(column, value)| (column == name).then_some(value))
}

impl Average {
    /// Put the average of the row's merged `sum` and `count` in its column, as a shard would have
    /// computed it from all of the rows.
    fn settle(&self, row: &mut GqlWireRow) -> Result<(), String> {
        let value = |name: &str| {
            column(row, name)
                .map(GqlWireValue::try_into_gql_value_ref)
                .transpose()
                .map(|value| value.unwrap_or(Value::Null))
                .map_err(|error| error.to_string())
        };
        let (sum, count) = (value(&self.sum)?, value(&self.count)?);
        let average = match count.as_i128() {
            None | Some(0) => Value::Null,
            Some(count) => {
                let count = i64::try_from(count).map_err(|error| error.to_string())?;
                if sum == Value::Null {
                    Value::Null
                } else {
                    eval_binary_numeric(sum, BinaryOp::Div, Value::Int64(count))
                        .map_err(|error| format!("avg across shards: {error:?}"))?
                }
            }
        };
        let average = GqlWireValue::try_from_value(&average).map_err(|error| error.to_string())?;
        row.columns.push((self.column.clone(), average));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::federation::merge::{empty_execute_plan_result, merge_execute_plan_result};
    use gleaph_message_sizing::ReplyExecution;
    use leaph_gql_planner::plan::Delivery;

    fn plans(query: &str) -> Vec<PhysicalPlan> {
        let program = leaph_gql::parser::parse(query).expect("parse");
        let block = program
            .transaction_activity
            .as_ref()
            .and_then(|tx| tx.body.as_ref())
            .expect("statement block");
        vec![
            leaph_gql_planner::build_block_plan_with_schema(
                block,
                None,
                &leaph_gql::type_check::NoSchema,
            )
            .expect("plan"),
        ]
    }

    fn read(query: &str) -> FederatedRead {
        federated_read(2, &plans(query), &BTreeMap::new()).expect("federated read")
    }

    fn shard_rows(rows: &[&[(&str, Value)]]) -> ExecutePlanResult {
        let rows: Vec<GqlWireRow> = rows
            .iter()
            .map(|row| GqlWireRow {
                columns: row
                    .iter()
                    .map(|(name, value)| {
                        (
                            (*name).to_owned(),
                            GqlWireValue::try_from_value(value).expect("wire value"),
                        )
                    })
                    .collect(),
            })
            .collect();
        let mut result = empty_execute_plan_result();
        result.row_count = rows.len() as u64;
        result.rows_blob = Some(GqlWireRows { rows }.encode_blob().expect("encode"));
        result
    }

    /// Merge the shards' rows as the Router does and finish them.
    fn finished(read: &FederatedRead, shards: Vec<ExecutePlanResult>) -> Vec<Vec<(String, Value)>> {
        let mut merged = empty_execute_plan_result();
        for shard in shards {
            merge_execute_plan_result(
                &mut merged,
                shard,
                read.merge_mode.clone(),
                ReplyExecution::NonReplicated,
            )
            .expect("merge");
        }
        if let Some(finish) = &read.finish {
            finish.apply(&mut merged, &BTreeMap::new()).expect("finish");
        }
        let rows = merged.rows_blob.map_or_else(Vec::new, |blob| {
            GqlWireRows::decode_blob(&blob)
                .expect("decode")
                .try_into_gql_rows()
                .expect("rows")
        });
        assert_eq!(merged.row_count, rows.len() as u64);
        rows
    }

    fn shard_ops(read: &FederatedRead) -> &[PlanOp] {
        read.dispatch_plans
            .as_ref()
            .and_then(|plans| plans.last())
            .map_or(&[], PhysicalPlan::ops)
    }

    fn text(value: &str) -> Value {
        Value::Text(value.into())
    }

    #[test]
    fn a_window_over_an_unprojected_key_keeps_its_end_on_each_shard_and_sorts_on_the_router() {
        let read = read("MATCH (n) RETURN n.name AS name ORDER BY n.age DESC OFFSET 1 LIMIT 2");
        let topk = shard_ops(&read)
            .iter()
            .find_map(|op| match op {
                PlanOp::TopK { k, offset, .. } => Some((k.clone(), offset.clone())),
                _ => None,
            })
            .expect("shards keep a top k");
        assert_eq!(topk, (literal(3), None));
        let hidden = hidden_column("order", 0);
        let rows = finished(
            &read,
            vec![
                shard_rows(&[
                    &[("name", text("ann")), (hidden.as_str(), Value::Int64(40))],
                    &[("name", text("cat")), (hidden.as_str(), Value::Int64(20))],
                ]),
                shard_rows(&[
                    &[("name", text("bob")), (hidden.as_str(), Value::Int64(30))],
                    &[("name", text("dan")), (hidden.as_str(), Value::Int64(10))],
                ]),
            ],
        );
        assert_eq!(
            rows,
            vec![
                vec![("name".to_owned(), text("bob"))],
                vec![("name".to_owned(), text("cat"))],
            ]
        );
    }

    #[test]
    fn rows_an_index_delivers_in_order_are_sorted_again_across_shards() {
        use leaph_gql::ast::CmpOp;
        use leaph_gql_planner::plan::ScanValue;
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::IndexScan {
                variable: "n".into(),
                property: "age".into(),
                value: ScanValue::Literal(Value::Int64(10)),
                cmp: CmpOp::Ge,
                property_projection: None,
                ordered_by_sort: Some(Delivery {
                    property: "age".into(),
                    order: KeyOrder::Ascending,
                }),
            },
            PlanOp::Project {
                columns: vec![ProjectColumn {
                    expr: Expr::new(ExprKind::PropertyAccess {
                        expr: Box::new(Expr::var("n")),
                        property: "name".into(),
                    }),
                    alias: Some("name".into()),
                }],
                distinct: false,
            },
        ]);
        let read = federated_read(2, &[plan], &BTreeMap::new()).expect("federated read");
        let hidden = hidden_column("order", 0);
        let rows = finished(
            &read,
            vec![
                shard_rows(&[
                    &[("name", text("ann")), (hidden.as_str(), Value::Int64(10))],
                    &[("name", text("cat")), (hidden.as_str(), Value::Int64(30))],
                ]),
                shard_rows(&[&[("name", text("bob")), (hidden.as_str(), Value::Int64(20))]]),
            ],
        );
        let names: Vec<Value> = rows.into_iter().flatten().map(|(_, value)| value).collect();
        assert_eq!(names, vec![text("ann"), text("bob"), text("cat")]);
    }

    #[test]
    fn rows_that_no_shard_matched_still_come_back_as_an_empty_batch() {
        let read = read("MATCH (n) RETURN n.name AS name ORDER BY name LIMIT 2");
        let finish = read.finish.as_ref().expect("an ordered window is finished");
        let mut merged = empty_execute_plan_result();
        for shard in [shard_rows(&[]), shard_rows(&[])] {
            merge_execute_plan_result(
                &mut merged,
                shard,
                read.merge_mode.clone(),
                ReplyExecution::NonReplicated,
            )
            .expect("merge");
        }
        finish.apply(&mut merged, &BTreeMap::new()).expect("finish");
        assert_eq!(merged.row_count, 0);
        let blob = merged.rows_blob.expect("a query's rows keep their blob");
        assert!(
            GqlWireRows::decode_blob(&blob)
                .expect("decode")
                .rows
                .is_empty()
        );
    }

    #[test]
    fn rows_a_having_filters_out_still_come_back_as_an_empty_batch() {
        let read = read("MATCH (n) RETURN n.name AS name GROUP BY name HAVING count(*) > 5");
        let finish = read.finish.as_ref().expect("a HAVING is finished");
        let mut merged = shard_rows(&[&[
            ("name", text("ann")),
            (hidden_column("having", 0).as_str(), Value::Int64(1)),
        ]]);
        finish.apply(&mut merged, &BTreeMap::new()).expect("finish");
        assert_eq!(merged.row_count, 0);
        assert!(merged.rows_blob.is_some(), "a query's rows keep their blob");
    }

    #[test]
    fn distinct_rows_from_several_shards_are_returned_once() {
        let read = read("MATCH (n) RETURN DISTINCT n.name AS name LIMIT 2");
        let rows = finished(
            &read,
            vec![
                shard_rows(&[&[("name", text("ann"))], &[("name", text("bob"))]]),
                shard_rows(&[&[("name", text("ann"))], &[("name", text("bob"))]]),
            ],
        );
        assert_eq!(rows.len(), 2);
        assert_ne!(rows[0], rows[1]);
    }

    #[test]
    fn groups_are_merged_before_their_order_and_limit() {
        let read = read(
            "MATCH (n) RETURN n.name AS name, count(*) AS c GROUP BY name ORDER BY c DESC LIMIT 1",
        );
        assert!(
            !shard_ops(&read)
                .iter()
                .any(|op| matches!(op, PlanOp::TopK { .. } | PlanOp::Limit { .. })),
            "a shard's partial groups are neither ordered nor cut"
        );
        // Each shard's own top group is `ann`, but `bob` has the most rows in all.
        let rows = finished(
            &read,
            vec![
                shard_rows(&[
                    &[("name", text("ann")), ("c", Value::Int64(3))],
                    &[("name", text("bob")), ("c", Value::Int64(2))],
                ]),
                shard_rows(&[
                    &[("name", text("ann")), ("c", Value::Int64(1))],
                    &[("name", text("bob")), ("c", Value::Int64(4))],
                ]),
            ],
        );
        assert_eq!(
            rows,
            vec![vec![
                ("c".to_owned(), Value::Int64(6)),
                ("name".to_owned(), text("bob")),
            ]]
        );
    }

    #[test]
    fn an_average_is_merged_from_every_shards_sum_and_count() {
        let read = read("MATCH (n) RETURN avg(n.age) AS a");
        let (sum, count) = (hidden_column("sum", 0), hidden_column("count", 0));
        let rows = finished(
            &read,
            vec![
                shard_rows(&[&[
                    (sum.as_str(), Value::Float64(30.0)),
                    (count.as_str(), Value::Int64(1)),
                ]]),
                shard_rows(&[&[
                    (sum.as_str(), Value::Float64(30.0)),
                    (count.as_str(), Value::Int64(3)),
                ]]),
            ],
        );
        // The average of the shards' averages would be 20.
        assert_eq!(rows, vec![vec![("a".to_owned(), Value::Float64(15.0))]]);
    }

    #[test]
    fn having_reads_an_aggregate_it_does_not_return() {
        let read = read("MATCH (n) RETURN n.name AS name GROUP BY name HAVING sum(n.age) > 50");
        let having = hidden_column("having", 0);
        let rows = finished(
            &read,
            vec![
                shard_rows(&[
                    &[("name", text("ann")), (having.as_str(), Value::Int64(40))],
                    &[("name", text("bob")), (having.as_str(), Value::Int64(10))],
                ]),
                shard_rows(&[
                    &[("name", text("ann")), (having.as_str(), Value::Int64(20))],
                    &[("name", text("bob")), (having.as_str(), Value::Int64(30))],
                ]),
            ],
        );
        assert_eq!(rows, vec![vec![("name".to_owned(), text("ann"))]]);
    }

    #[test]
    fn an_aggregate_that_does_not_merge_is_refused_once_two_shards_answer() {
        let read = read("MATCH (n) RETURN count(DISTINCT n.name) AS c");
        assert_eq!(read.merge_mode, FederatedMergeMode::OneShard);
        let mut merged = empty_execute_plan_result();
        merge_execute_plan_result(
            &mut merged,
            shard_rows(&[&[("c", Value::Int64(2))]]),
            read.merge_mode.clone(),
            ReplyExecution::NonReplicated,
        )
        .expect("one shard's rows");
        let refused = merge_execute_plan_result(
            &mut merged,
            shard_rows(&[&[("c", Value::Int64(2))]]),
            read.merge_mode.clone(),
            ReplyExecution::NonReplicated,
        );
        assert!(matches!(refused, Err(RouterError::NotImplemented(_))));
    }

    #[test]
    fn a_plain_aggregate_merges_without_a_finish_beyond_its_having() {
        assert!(plain_aggregate_merge(&plans("MATCH (n) RETURN count(*) AS c")).is_some());
        assert!(
            plain_aggregate_merge(&plans(
                "MATCH (n) RETURN n.name AS name, count(*) AS c GROUP BY name ORDER BY c LIMIT 2"
            ))
            .is_none(),
            "the index fast path does not order or cut groups"
        );
    }
}
