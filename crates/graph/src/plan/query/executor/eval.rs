//! Expression evaluation, projection, and binding materialization.

use gleaph_graph_kernel::entry::TaggedEdgeLabelId;
use gleaph_graph_kernel::name_index::{LabelIndex, PropertyIndex};
use std::cell::RefCell;
use std::collections::BTreeMap;

use jiff::Unit;

use crate::edge_inline_property_scalar_codec::decode_edge_inline_property_scalar;
#[cfg(feature = "cypher")]
use crate::plan::cypher_function::eval_cypher_function;
#[cfg(feature = "cypher")]
use crate::plan::expr_evaluator::truthy;
use gleaph_graph_kernel::entry::VertexId;
use gleaph_graph_kernel::entry::{EdgeLabelId, EdgeSlotIndex, PropertyId};
use gleaph_graph_kernel::federation::ElementIdEncodingKey;
use gleaph_graph_kernel::path::GraphPathVertexId;
use gleaph_graph_kernel::plan_exec::{ResolvedInlineSchema, ResolvedInlineStructField};
use leaph_gql::Value;
#[cfg(feature = "cypher")]
use leaph_gql::ast::CypherFunction;
#[cfg(feature = "cypher")]
use leaph_gql::ast::ListQuantifier;
use leaph_gql::ast::{CmpOp, DurationQualifier, Expr, ExprKind, ObjectName, TruthValue};
use leaph_gql::types::LabelExpr;
use leaph_gql_planner::plan::{ProjectColumn, Str};

use super::super::error::PlanQueryError;
use super::super::row::PlanRow;
use super::PlanBinding;
use super::bindings::EdgeBinding;
#[cfg(feature = "cypher")]
use super::bindings::{
    edge_group_element_at_index, path_group_element_at_index, vertex_group_element_at_index,
};
use super::context::QueryExprEvaluator;
use super::path::{
    catalog_label_from_lara, edge_element_id_bytes, local_shard_id, path_binding_to_value,
    vertex_element_id_bytes,
};
use crate::facade::{GraphStore, PropertyNames};
use crate::gql_execution_context::try_eval_runtime_function_call;
#[cfg(feature = "cypher")]
use crate::plan::expr_evaluator::eval_string_predicate_expr;
use crate::plan::expr_evaluator::{
    SearchedCaseWhenOutcome, eval_abs_expr, eval_acos_expr, eval_and_expr, eval_asin_expr,
    eval_atan_expr, eval_binary_expr, eval_cast_expr, eval_ceil_expr, eval_compare_expr,
    eval_concat_expr, eval_cos_expr, eval_cosh_expr, eval_cot_expr, eval_degrees_expr,
    eval_exp_expr, eval_floor_expr, eval_in_list_expr, eval_ln_expr, eval_log_expr,
    eval_log10_expr, eval_mod_expr, eval_not_expr, eval_or_expr, eval_power_expr,
    eval_radians_expr, eval_sin_expr, eval_sinh_expr, eval_sqrt_expr, eval_tan_expr,
    eval_tanh_expr, eval_unary_expr, eval_xor_expr, searched_case_when_outcome,
};
use crate::plan::time::{
    current_date_value, current_datetime_value, current_local_datetime_value,
    current_local_time_value, current_time_value,
};

pub(crate) fn eval_sort_expr(
    evaluator: &QueryExprEvaluator<'_>,
    row: &PlanRow,
    expr: &Expr,
) -> Result<Value, PlanQueryError> {
    match evaluator.eval_expr(row, expr) {
        Ok(value) => Ok(value),
        Err(PlanQueryError::MissingBinding { .. }) => {
            let projected_name = expression_name(expr);
            match row.get(&projected_name) {
                Some(PlanBinding::Value(value)) => Ok(value.clone()),
                Some(binding) => binding_to_value(
                    evaluator.store,
                    &evaluator.element_id_key,
                    evaluator.names(),
                    binding,
                ),
                None => Err(PlanQueryError::MissingBinding {
                    variable: projected_name,
                }),
            }
        }
        Err(err) => Err(err),
    }
}

#[cfg(feature = "cypher")]
/// The rows a list comprehension's or list predicate's body runs on: `row` with `variable` bound
/// to each element of `list`, or `None` when `list` is null.
#[cfg(feature = "cypher")]
fn element_rows(
    evaluator: &QueryExprEvaluator<'_>,
    row: &PlanRow,
    variable: &str,
    list: &Expr,
) -> Result<Option<Vec<PlanRow>>, PlanQueryError> {
    match evaluator.eval_expr(row, list)? {
        Value::Null => Ok(None),
        Value::List(items) => Ok(Some(
            items
                .into_iter()
                .map(|item| row.with_element(variable, item))
                .collect(),
        )),
        other => Err(PlanQueryError::UnsupportedExpression {
            expression: format!("iteration over a non-list value {other:?}"),
        }),
    }
}

/// `[x IN list WHERE filter | project]`: the elements `filter` keeps, each mapped by `project`.
#[cfg(feature = "cypher")]
fn eval_list_comprehension(
    evaluator: &QueryExprEvaluator<'_>,
    row: &PlanRow,
    variable: &str,
    list: &Expr,
    filter: Option<&Expr>,
    project: Option<&Expr>,
) -> Result<Value, PlanQueryError> {
    let Some(rows) = element_rows(evaluator, row, variable, list)? else {
        return Ok(Value::Null);
    };
    let mut out = Vec::with_capacity(rows.len());
    for element in rows {
        if let Some(filter) = filter
            && truthy(evaluator.eval_expr(&element, filter)?).map_err(PlanQueryError::from)?
                != Some(true)
        {
            continue;
        }
        out.push(match project {
            Some(project) => evaluator.eval_expr(&element, project)?,
            None => evaluator.eval_expr(&element, &Expr::var(variable))?,
        });
    }
    Ok(Value::List(out))
}

/// `all|any|none|single(x IN list WHERE predicate)` in three-valued logic: a null list or a
/// null predicate that could change the answer gives null.
#[cfg(feature = "cypher")]
fn eval_list_predicate(
    evaluator: &QueryExprEvaluator<'_>,
    row: &PlanRow,
    quantifier: ListQuantifier,
    variable: &str,
    list: &Expr,
    predicate: &Expr,
) -> Result<Value, PlanQueryError> {
    let Some(rows) = element_rows(evaluator, row, variable, list)? else {
        return Ok(Value::Null);
    };
    let (mut holds, mut unknown) = (0_usize, 0_usize);
    for element in &rows {
        match truthy(evaluator.eval_expr(element, predicate)?).map_err(PlanQueryError::from)? {
            Some(true) => holds += 1,
            Some(false) => {}
            None => unknown += 1,
        }
    }
    let fails = rows.len().saturating_sub(holds).saturating_sub(unknown);
    let answer = match quantifier {
        ListQuantifier::All if fails > 0 => Some(false),
        ListQuantifier::Any | ListQuantifier::None if holds > 0 => {
            Some(quantifier == ListQuantifier::Any)
        }
        ListQuantifier::Single if holds > 1 => Some(false),
        _ if unknown > 0 => None,
        ListQuantifier::All => Some(true),
        ListQuantifier::Any => Some(false),
        ListQuantifier::None => Some(true),
        ListQuantifier::Single => Some(holds == 1),
    };
    Ok(answer.map_or(Value::Null, Value::Bool))
}

fn eval_list_index_value(
    evaluator: &QueryExprEvaluator<'_>,
    row: &PlanRow,
    list: &Expr,
    index: &Expr,
) -> Result<Value, PlanQueryError> {
    if let ExprKind::Variable(name) = &list.kind {
        let index_value = evaluator.eval_expr(row, index)?;
        let idx = list_index_to_i64(&index_value)?;
        return match row.get(name.as_str()) {
            Some(PlanBinding::EdgeGroup(edges)) => edge_group_element_at_index(edges, idx)
                .map(|edge| edge_to_value(evaluator.store, evaluator.names(), edge.clone()))
                .transpose()?
                .map_or(Ok(Value::Null), Ok),
            Some(PlanBinding::VertexGroup(vertices)) => {
                vertex_group_element_at_index(vertices, idx)
                    .map(|vertex_id| {
                        vertex_to_value(
                            evaluator.store,
                            evaluator.names(),
                            vertex_id,
                            &VertexProperties::default(),
                        )
                    })
                    .transpose()?
                    .map_or(Ok(Value::Null), Ok)
            }
            Some(PlanBinding::PathGroup(paths)) => match path_group_element_at_index(paths, idx) {
                Some(pb) => Ok(path_binding_to_value(
                    evaluator.store,
                    &evaluator.element_id_key,
                    pb,
                )),
                None => Ok(Value::Null),
            },
            Some(binding) => {
                let value = binding_to_value(
                    evaluator.store,
                    &evaluator.element_id_key,
                    evaluator.names(),
                    binding,
                )?;
                list_index_into_value(&value, idx)
            }
            None => Err(PlanQueryError::MissingBinding {
                variable: name.clone(),
            }),
        };
    }
    let list_value = evaluator.eval_expr(row, list)?;
    let index_value = evaluator.eval_expr(row, index)?;
    let idx = list_index_to_i64(&index_value)?;
    list_index_into_value(&list_value, idx)
}

fn list_index_to_i64(value: &Value) -> Result<i64, PlanQueryError> {
    match value {
        Value::Int64(v) => Ok(*v),
        Value::Int32(v) => Ok(i64::from(*v)),
        Value::Uint64(v) => i64::try_from(*v).map_err(|_| PlanQueryError::InvalidExpressionValue {
            expression: format!("list index out of range: {v}"),
        }),
        Value::Null => Err(PlanQueryError::InvalidExpressionValue {
            expression: "list index is null".into(),
        }),
        other => Err(PlanQueryError::InvalidExpressionValue {
            expression: format!("list index must be integral, got {other:?}"),
        }),
    }
}

fn list_index_into_value(list: &Value, index: i64) -> Result<Value, PlanQueryError> {
    let Value::List(items) = list else {
        return Err(PlanQueryError::InvalidExpressionValue {
            expression: format!("list index requires a list, got {list:?}"),
        });
    };
    if items.is_empty() {
        return Ok(Value::Null);
    }
    let len = items.len() as i64;
    let idx = if index < 0 { len + index } else { index };
    Ok(items
        .get(usize::try_from(idx).unwrap_or(items.len()))
        .cloned()
        .unwrap_or(Value::Null))
}

/// Reads an inline edge property if `(label_id, property_id)` matches the Router-resolved
/// inline schema for this concrete edge label. Returns `Ok(None)` when the property is not the
/// inline slot, allowing the caller to fall back to the sidecar property store. Returns an error
/// when the inline slot matches but the inline property/schema is malformed, missing, or unsupported.
pub(crate) fn try_read_inline_edge_property(
    edge: &EdgeBinding,
    property_id: PropertyId,
    resolved_labels: Option<&LabelIndex>,
) -> Result<Option<Value>, PlanQueryError> {
    let Some(label) = crate::edge_inline_property_schema::resolved_edge_label_with(
        resolved_labels,
        EdgeLabelId::from_raw(edge.handle.label_id.raw()),
    ) else {
        return Ok(None);
    };
    let Some(inline_schema) = label.inline_schema() else {
        return Ok(None);
    };
    if inline_schema.property_id() != property_id {
        return Ok(None);
    }

    let bytes = edge.inline_property_bytes_slice();
    let required_width = usize::from(label.inline_property_profile.required_byte_width());
    if required_width == 0 {
        return Err(PlanQueryError::InvalidExpressionValue {
            expression: format!(
                "inline property read for label {} requires a non-zero inline property byte width",
                edge.handle.label_id.raw()
            ),
        });
    }
    if bytes.len() != required_width {
        return Err(PlanQueryError::InvalidExpressionValue {
            expression: format!(
                "inline inline property byte width mismatch for label {}: expected {} bytes, got {}",
                edge.handle.label_id.raw(),
                required_width,
                bytes.len()
            ),
        });
    }

    match inline_schema {
        ResolvedInlineSchema::Scalar { .. } => {
            decode_edge_inline_property_scalar(&label.inline_property_profile, bytes)
                .map(Some)
                .map_err(|err| PlanQueryError::InvalidExpressionValue {
                    expression: format!(
                        "inline property bytes decode error for label {}: {err}",
                        edge.handle.label_id.raw()
                    ),
                })
        }
        ResolvedInlineSchema::Struct { fields, .. } => {
            validate_and_decode_inline_struct(edge.handle.label_id.raw(), bytes, fields).map(Some)
        }
    }
}

pub(crate) fn validate_and_decode_inline_struct(
    label_id_raw: u16,
    inline_property_bytes: &[u8],
    fields: &[ResolvedInlineStructField],
) -> Result<Value, PlanQueryError> {
    if fields.is_empty() {
        return Err(PlanQueryError::InvalidExpressionValue {
            expression: format!("inline struct schema for label {label_id_raw} has no fields"),
        });
    }

    let mut field_width_sum: u16 = 0;
    let mut previous_end: u16 = 0;
    let mut seen_names = std::collections::HashSet::new();
    for (idx, field) in fields.iter().enumerate() {
        if !seen_names.insert(field.name.clone()) {
            return Err(PlanQueryError::InvalidExpressionValue {
                expression: format!(
                    "inline struct field name `{}` is duplicated for label {label_id_raw}",
                    field.name
                ),
            });
        }
        let width = field.profile.required_byte_width();
        if width == 0 {
            return Err(PlanQueryError::InvalidExpressionValue {
                expression: format!(
                    "inline struct field {} for label {label_id_raw} has zero byte width",
                    field.name
                ),
            });
        }
        field_width_sum = field_width_sum.checked_add(width).ok_or_else(|| {
            PlanQueryError::InvalidExpressionValue {
                expression: format!(
                    "inline struct field width sum for label {label_id_raw} overflows"
                ),
            }
        })?;

        if idx > 0 && field.byte_offset < previous_end {
            return Err(PlanQueryError::InvalidExpressionValue {
                expression: format!(
                    "inline struct field {} for label {label_id_raw} overlaps previous field (offset {} < end {})",
                    field.name, field.byte_offset, previous_end
                ),
            });
        }
        previous_end = field.byte_offset.checked_add(width).ok_or_else(|| {
            PlanQueryError::InvalidExpressionValue {
                expression: format!(
                    "inline struct field {} for label {label_id_raw} extends past u16 bounds",
                    field.name
                ),
            }
        })?;
    }

    if usize::from(field_width_sum) != inline_property_bytes.len() {
        return Err(PlanQueryError::InvalidExpressionValue {
            expression: format!(
                "inline struct inline property byte width mismatch for label {label_id_raw}: expected {field_width_sum} bytes, got {}",
                inline_property_bytes.len()
            ),
        });
    }

    let mut record_fields = Vec::with_capacity(fields.len());
    for field in fields {
        let start = usize::from(field.byte_offset);
        let end = start + usize::from(field.profile.required_byte_width());
        if end > inline_property_bytes.len() {
            return Err(PlanQueryError::InvalidExpressionValue {
                expression: format!(
                    "inline struct field {} for label {label_id_raw} exceeds inline property bytes bounds (offset {} + width {} > {})",
                    field.name,
                    field.byte_offset,
                    field.profile.required_byte_width(),
                    inline_property_bytes.len()
                ),
            });
        }
        let value =
            decode_edge_inline_property_scalar(&field.profile, &inline_property_bytes[start..end])
                .map_err(|err| PlanQueryError::InvalidExpressionValue {
                    expression: format!(
                        "inline struct field {} decode error for label {label_id_raw}: {err}",
                        field.name
                    ),
                })?;
        insert_inline_record_field(&mut record_fields, &field.name, value)?;
    }

    Ok(Value::Record(record_fields))
}

fn insert_inline_record_field(
    fields: &mut Vec<(String, Value)>,
    path: &str,
    value: Value,
) -> Result<(), PlanQueryError> {
    let mut parts = path.split('.');
    let name = parts.next().unwrap_or_default();
    if name.is_empty() {
        return Err(PlanQueryError::InvalidExpressionValue {
            expression: "inline struct field path is empty".into(),
        });
    }
    let Some(rest) = parts.next() else {
        fields.push((name.to_owned(), value));
        return Ok(());
    };
    let mut nested_path = rest.to_owned();
    for part in parts {
        nested_path.push('.');
        nested_path.push_str(part);
    }
    let Some((_, existing)) = fields.iter_mut().find(|(field, _)| field == name) else {
        let mut nested = Vec::new();
        insert_inline_record_field(&mut nested, &nested_path, value)?;
        fields.push((name.to_owned(), Value::Record(nested)));
        return Ok(());
    };
    let Value::Record(nested) = existing else {
        return Err(PlanQueryError::InvalidExpressionValue {
            expression: format!("inline struct field path `{path}` conflicts with a scalar"),
        });
    };
    insert_inline_record_field(nested, &nested_path, value)
}

impl QueryExprEvaluator<'_> {
    pub(crate) fn eval_expr(&self, row: &PlanRow, expr: &Expr) -> Result<Value, PlanQueryError> {
        match &expr.kind {
            ExprKind::Literal(value) => Ok(value.clone()),
            ExprKind::Paren(inner) => self.eval_expr(row, inner),
            ExprKind::Variable(name) => binding_to_value(
                self.store,
                &self.element_id_key,
                self.names(),
                row.get(name)
                    .ok_or_else(|| PlanQueryError::MissingBinding {
                        variable: name.clone(),
                    })?,
            ),
            ExprKind::ElementId(expr) => self.eval_element_id(row, expr),
            #[cfg(feature = "cypher")]
            ExprKind::Labels(expr) => self.eval_labels(row, expr),
            #[cfg(feature = "cypher")]
            ExprKind::Label(expr) => self.eval_single_label(row, expr),
            ExprKind::Parameter(name) => self
                .parameters
                .get(crate::plan::query::param_map_key(name))
                .cloned()
                .ok_or_else(|| PlanQueryError::MissingParameter { name: name.clone() }),
            ExprKind::PropertyAccess { expr, property } => self.eval_property(row, expr, property),
            ExprKind::UnaryOp { op, expr } => {
                let value = self.eval_expr(row, expr)?;
                eval_unary_expr(*op, value).map_err(PlanQueryError::from)
            }
            ExprKind::BinaryOp { left, op, right } => {
                let left = self.eval_expr(row, left)?;
                let right = self.eval_expr(row, right)?;
                eval_binary_expr(left, *op, right).map_err(PlanQueryError::from)
            }
            ExprKind::Not(expr) => {
                let value = self.eval_expr(row, expr)?;
                eval_not_expr(value).map_err(PlanQueryError::from)
            }
            ExprKind::And(left, right) => {
                let left = self.eval_expr(row, left)?;
                let right = self.eval_expr(row, right)?;
                eval_and_expr(left, right).map_err(PlanQueryError::from)
            }
            ExprKind::Or(left, right) => {
                let left = self.eval_expr(row, left)?;
                let right = self.eval_expr(row, right)?;
                eval_or_expr(left, right).map_err(PlanQueryError::from)
            }
            ExprKind::Xor(left, right) => {
                let left = self.eval_expr(row, left)?;
                let right = self.eval_expr(row, right)?;
                eval_xor_expr(left, right).map_err(PlanQueryError::from)
            }
            ExprKind::Compare { left, op, right } => {
                // A comparison over a direct group-edge property access (`e.distance = 5` on a
                // quantified path) quantifies over the hops: every element must satisfy the
                // predicate. This mirrors the schema-fused `edge_inline_property_predicate`
                // contract, which prunes each hop during var_len expansion, so residual filters
                // stay equivalent when the planner cannot fuse (no schema at plan time).
                if let Some(matched) =
                    self.eval_group_edge_property_compare(row, left, *op, right)?
                {
                    return Ok(Value::Bool(matched));
                }
                let left = self.eval_expr(row, left)?;
                let right = self.eval_expr(row, right)?;
                eval_compare_expr(left, *op, right).map_err(PlanQueryError::from)
            }
            ExprKind::InList {
                expr,
                list,
                negated,
            } => {
                let left = self.eval_expr(row, expr)?;
                let mut elements = Vec::with_capacity(list.len());
                for element in list {
                    elements.push(self.eval_expr(row, element)?);
                }
                let matched = eval_in_list_expr(left, &elements)?;
                if *negated {
                    eval_not_expr(matched).map_err(PlanQueryError::from)
                } else {
                    Ok(matched)
                }
            }
            ExprKind::IsNull(expr) => Ok(Value::Bool(self.eval_expr(row, expr)? == Value::Null)),
            ExprKind::IsNotNull(expr) => Ok(Value::Bool(self.eval_expr(row, expr)? != Value::Null)),
            #[cfg(feature = "cypher")]
            ExprKind::StringPredicate {
                expr,
                kind,
                pattern,
                negated,
                escape,
            } => {
                let left = self.eval_expr(row, expr)?;
                let pattern = self.eval_expr(row, pattern)?;
                // A missing ESCAPE clause evaluates to no escape value
                // (default backslash); an explicit clause — including `$param`
                // — evaluates per row, so single-character enforcement stays
                // in `eval_string_predicate_expr` and fails closed there.
                let escape = escape
                    .as_ref()
                    .map(|e| self.eval_expr(row, e))
                    .transpose()?;
                let matched = eval_string_predicate_expr(left, *kind, pattern, escape)?;
                if *negated {
                    eval_not_expr(matched).map_err(PlanQueryError::from)
                } else {
                    Ok(matched)
                }
            }
            ExprKind::IsLabeled {
                expr,
                label,
                negated,
            } => {
                let matched = self.eval_is_labeled(row, expr, label)?;
                Ok(Value::Bool(if *negated { !matched } else { matched }))
            }
            ExprKind::IsTruth {
                expr,
                value,
                negated,
            } => {
                let evaluated = self.eval_expr(row, expr)?;
                let matched = matches!(
                    (evaluated, *value),
                    (Value::Bool(true), TruthValue::True)
                        | (Value::Bool(false), TruthValue::False)
                        | (Value::Null, TruthValue::Unknown),
                );
                Ok(Value::Bool(if *negated { !matched } else { matched }))
            }
            ExprKind::Concat(left, right) => {
                let left = self.eval_expr(row, left)?;
                let right = self.eval_expr(row, right)?;
                eval_concat_expr(left, right).map_err(PlanQueryError::from)
            }
            ExprKind::Coalesce(exprs) => {
                for expr in exprs {
                    let value = self.eval_expr(row, expr)?;
                    if value != Value::Null {
                        return Ok(value);
                    }
                }
                Ok(Value::Null)
            }
            ExprKind::Abs(inner) => {
                let value = self.eval_expr(row, inner)?;
                eval_abs_expr(value).map_err(PlanQueryError::from)
            }
            ExprKind::Floor(inner) => {
                let value = self.eval_expr(row, inner)?;
                eval_floor_expr(value).map_err(PlanQueryError::from)
            }
            ExprKind::Ceil(inner) => {
                let value = self.eval_expr(row, inner)?;
                eval_ceil_expr(value).map_err(PlanQueryError::from)
            }
            ExprKind::Sqrt(inner) => {
                let value = self.eval_expr(row, inner)?;
                eval_sqrt_expr(value).map_err(PlanQueryError::from)
            }
            ExprKind::Exp(inner) => {
                let value = self.eval_expr(row, inner)?;
                eval_exp_expr(value).map_err(PlanQueryError::from)
            }
            ExprKind::Ln(inner) => {
                let value = self.eval_expr(row, inner)?;
                eval_ln_expr(value).map_err(PlanQueryError::from)
            }
            ExprKind::Log10(inner) => {
                let value = self.eval_expr(row, inner)?;
                eval_log10_expr(value).map_err(PlanQueryError::from)
            }
            ExprKind::Sin(inner) => {
                let value = self.eval_expr(row, inner)?;
                eval_sin_expr(value).map_err(PlanQueryError::from)
            }
            ExprKind::Cos(inner) => {
                let value = self.eval_expr(row, inner)?;
                eval_cos_expr(value).map_err(PlanQueryError::from)
            }
            ExprKind::Tan(inner) => {
                let value = self.eval_expr(row, inner)?;
                eval_tan_expr(value).map_err(PlanQueryError::from)
            }
            ExprKind::Asin(inner) => {
                let value = self.eval_expr(row, inner)?;
                eval_asin_expr(value).map_err(PlanQueryError::from)
            }
            ExprKind::Acos(inner) => {
                let value = self.eval_expr(row, inner)?;
                eval_acos_expr(value).map_err(PlanQueryError::from)
            }
            ExprKind::Atan(inner) => {
                let value = self.eval_expr(row, inner)?;
                eval_atan_expr(value).map_err(PlanQueryError::from)
            }
            ExprKind::Degrees(inner) => {
                let value = self.eval_expr(row, inner)?;
                eval_degrees_expr(value).map_err(PlanQueryError::from)
            }
            ExprKind::Radians(inner) => {
                let value = self.eval_expr(row, inner)?;
                eval_radians_expr(value).map_err(PlanQueryError::from)
            }
            ExprKind::Cot(inner) => {
                let value = self.eval_expr(row, inner)?;
                eval_cot_expr(value).map_err(PlanQueryError::from)
            }
            ExprKind::Sinh(inner) => {
                let value = self.eval_expr(row, inner)?;
                eval_sinh_expr(value).map_err(PlanQueryError::from)
            }
            ExprKind::Cosh(inner) => {
                let value = self.eval_expr(row, inner)?;
                eval_cosh_expr(value).map_err(PlanQueryError::from)
            }
            ExprKind::Tanh(inner) => {
                let value = self.eval_expr(row, inner)?;
                eval_tanh_expr(value).map_err(PlanQueryError::from)
            }
            ExprKind::Cast { expr, target } => {
                let value = self.eval_expr(row, expr)?;
                eval_cast_expr(value, target).map_err(PlanQueryError::from)
            }
            ExprKind::Mod(left, right) => {
                let left = self.eval_expr(row, left)?;
                let right = self.eval_expr(row, right)?;
                eval_mod_expr(left, right).map_err(PlanQueryError::from)
            }
            ExprKind::Log(left, right) => {
                let left = self.eval_expr(row, left)?;
                let right = self.eval_expr(row, right)?;
                eval_log_expr(left, right).map_err(PlanQueryError::from)
            }
            ExprKind::Power(left, right) => {
                let left = self.eval_expr(row, left)?;
                let right = self.eval_expr(row, right)?;
                eval_power_expr(left, right).map_err(PlanQueryError::from)
            }
            ExprKind::CaseSimple {
                operand,
                when_clauses,
                else_clause,
            } => {
                let operand = self.eval_expr(row, operand)?;
                for clause in when_clauses {
                    let condition = self.eval_expr(row, &clause.condition)?;
                    if operand == Value::Null || condition == Value::Null {
                        continue;
                    }
                    if eval_compare_expr(operand.clone(), CmpOp::Eq, condition).ok()
                        == Some(Value::Bool(true))
                    {
                        return self.eval_expr(row, &clause.result);
                    }
                }
                match else_clause {
                    Some(expr) => self.eval_expr(row, expr),
                    None => Ok(Value::Null),
                }
            }
            ExprKind::CaseSearched {
                when_clauses,
                else_clause,
            } => {
                for clause in when_clauses {
                    let condition = self.eval_expr(row, &clause.condition)?;
                    if searched_case_when_outcome(condition).map_err(PlanQueryError::from)?
                        == SearchedCaseWhenOutcome::Match
                    {
                        return self.eval_expr(row, &clause.result);
                    }
                }
                match else_clause {
                    Some(expr) => self.eval_expr(row, expr),
                    None => Ok(Value::Null),
                }
            }
            ExprKind::NullIf(left, right) => {
                let left = self.eval_expr(row, left)?;
                let right = self.eval_expr(row, right)?;
                if left == Value::Null || right == Value::Null {
                    return Ok(left);
                }
                let equal = eval_compare_expr(left.clone(), CmpOp::Eq, right)
                    .map_err(PlanQueryError::from)?;
                if equal == Value::Bool(true) {
                    Ok(Value::Null)
                } else {
                    Ok(left)
                }
            }
            ExprKind::ListLiteral(items) | ExprKind::ListConstructor { items, .. } => items
                .iter()
                .map(|expr| self.eval_expr(row, expr))
                .collect::<Result<Vec<_>, _>>()
                .map(Value::List),
            ExprKind::RecordLiteral(fields) | ExprKind::RecordConstructor(fields) => fields
                .iter()
                .map(|(name, expr)| self.eval_expr(row, expr).map(|value| (name.clone(), value)))
                .collect::<Result<Vec<_>, _>>()
                .map(Value::Record),
            ExprKind::Aggregate { .. } => {
                let Some(specs) = self.aggregate_specs else {
                    return Err(PlanQueryError::UnsupportedExpression {
                        expression: "aggregate".to_owned(),
                    });
                };
                super::super::aggregate::resolve_aggregate_from_row(row, expr, specs)
            }
            #[cfg(feature = "cypher")]
            ExprKind::ListIndex { list, index } => eval_list_index_value(self, row, list, index),
            #[cfg(feature = "cypher")]
            ExprKind::ListComprehension {
                variable,
                list,
                filter,
                project,
            } => eval_list_comprehension(
                self,
                row,
                variable,
                list,
                filter.as_deref(),
                project.as_deref(),
            ),
            #[cfg(feature = "cypher")]
            ExprKind::ListPredicate {
                quantifier,
                variable,
                list,
                predicate,
            } => eval_list_predicate(self, row, *quantifier, variable, list, predicate),
            #[cfg(feature = "cypher")]
            ExprKind::Reduce {
                accumulator,
                init,
                variable,
                list,
                step,
            } => {
                let mut value = self.eval_expr(row, init)?;
                let Some(rows) = element_rows(self, row, variable, list)? else {
                    return Ok(Value::Null);
                };
                for element in rows {
                    value = self.eval_expr(&element.with_element(accumulator, value), step)?;
                }
                Ok(value)
            }
            ExprKind::Cardinality { expr, .. } => {
                if let ExprKind::Variable(name) = &expr.kind {
                    match row.get(name.as_str()) {
                        Some(PlanBinding::EdgeGroup(edges)) => {
                            return Ok(Value::Int64(edges.len() as i64));
                        }
                        Some(PlanBinding::VertexGroup(vertices)) => {
                            return Ok(Value::Int64(vertices.len() as i64));
                        }
                        Some(PlanBinding::PathGroup(paths)) => {
                            return Ok(Value::Int64(paths.len() as i64));
                        }
                        Some(binding) => {
                            let value = binding_to_value(
                                self.store,
                                &self.element_id_key,
                                self.names(),
                                binding,
                            )?;
                            if let Value::List(items) = value {
                                return Ok(Value::Int64(items.len() as i64));
                            }
                        }
                        None => {
                            return Err(PlanQueryError::MissingBinding {
                                variable: name.clone(),
                            });
                        }
                    }
                }
                let value = self.eval_expr(row, expr)?;
                match value {
                    Value::List(items) => Ok(Value::Int64(items.len() as i64)),
                    Value::Null => Ok(Value::Null),
                    other => Err(PlanQueryError::InvalidExpressionValue {
                        expression: format!("CARDINALITY expects a list, got {other:?}"),
                    }),
                }
            }
            ExprKind::FunctionCall {
                name,
                args,
                distinct,
            } => {
                #[cfg(feature = "cypher")]
                if let Some(function) = CypherFunction::of_call(name, *distinct) {
                    return self.eval_cypher_function(row, function, args);
                }
                if let Some(value) = self.eval_element_label_function(row, name, args, *distinct)? {
                    return Ok(value);
                }
                match try_eval_runtime_function_call(self.caller, name, args, *distinct) {
                    Ok(Some(value)) => Ok(value),
                    Ok(None) => Err(PlanQueryError::UnsupportedExpression {
                        expression: format!("{:?}", expr.kind),
                    }),
                    Err(e) => Err(e.into()),
                }
            }
            ExprKind::CurrentTimestamp => Ok(current_datetime_value()),
            ExprKind::CurrentLocalTimestamp => Ok(current_local_datetime_value()),
            ExprKind::CurrentDate => Ok(current_date_value()),
            ExprKind::CurrentTime => Ok(current_time_value()),
            ExprKind::CurrentLocalTime => Ok(current_local_time_value()),
            ExprKind::DateLiteral(args) | ExprKind::DateFunction(args) => self
                .eval_temporal_constructor(row, args, "DATE", |s| {
                    leaph_gql::temporal::parse_date(s).map(Value::Date)
                }),
            ExprKind::TimeLiteral(args) | ExprKind::TimeFunction(args) => self
                .eval_temporal_constructor(row, args, "TIME", |s| {
                    leaph_gql::temporal::parse_time(s).map(Value::LocalTime)
                }),
            ExprKind::LocalTimeFunction(args) => {
                self.eval_temporal_constructor(row, args, "LOCAL_TIME", |s| {
                    leaph_gql::temporal::parse_local_time(s).map(Value::LocalTime)
                })
            }
            ExprKind::ZonedTimeFunction(args) => {
                self.eval_temporal_constructor(row, args, "ZONED_TIME", |s| {
                    leaph_gql::temporal::parse_zoned_time(s)
                        .map(|(nanos, tz)| Value::ZonedTime(nanos, tz))
                })
            }
            ExprKind::DatetimeLiteral(args) => {
                self.eval_temporal_constructor(row, args, "DATETIME", |s| {
                    leaph_gql::temporal::parse_datetime(s)
                        .map(|(secs, nanos)| Value::DateTime(secs, nanos))
                })
            }
            ExprKind::LocalDatetimeFunction(args) => {
                self.eval_temporal_constructor(row, args, "LOCAL_DATETIME", |s| {
                    leaph_gql::temporal::parse_local_datetime(s)
                        .map(|(secs, nanos)| Value::LocalDateTime(secs, nanos))
                })
            }
            ExprKind::ZonedDatetimeFunction(args) => {
                self.eval_temporal_constructor(row, args, "ZONED_DATETIME", |s| {
                    leaph_gql::temporal::parse_zoned_datetime(s)
                        .map(|(secs, nanos, tz)| Value::ZonedDateTime(secs, nanos, tz))
                })
            }
            ExprKind::TimestampLiteral(args) => {
                self.eval_temporal_constructor(row, args, "TIMESTAMP", |s| {
                    leaph_gql::temporal::parse_local_datetime(s)
                        .map(|(secs, nanos)| Value::LocalDateTime(secs, nanos))
                })
            }
            ExprKind::DurationLiteral(args) | ExprKind::DurationFunction(args) => self
                .eval_temporal_constructor(row, args, "DURATION", |s| {
                    leaph_gql::temporal::parse_duration(s)
                        .map(|(months, nanos)| Value::Duration(months, nanos))
                }),
            ExprKind::DurationBetween {
                left,
                right,
                qualifier,
            } => self.eval_duration_between(row, left, right, qualifier.as_ref()),
            _ => Err(PlanQueryError::UnsupportedExpression {
                expression: format!("{:?}", expr.kind),
            }),
        }
    }

    /// Evaluate a temporal constructor expression that expects exactly one string
    /// argument (possibly wrapped in `ExprKind::Literal(Value::Text(...))`).
    fn eval_temporal_constructor(
        &self,
        row: &PlanRow,
        args: &[Expr],
        name: &str,
        parse: impl FnOnce(&str) -> Option<Value>,
    ) -> Result<Value, PlanQueryError> {
        if args.len() != 1 {
            return Err(PlanQueryError::InvalidExpressionValue {
                expression: format!("{name} expects exactly one string argument"),
            });
        }
        let value = self.eval_expr(row, &args[0])?;
        let Value::Text(s) = value else {
            return Err(PlanQueryError::InvalidExpressionValue {
                expression: format!("{name} expects a string argument, got {value:?}"),
            });
        };
        parse(&s).ok_or_else(|| PlanQueryError::InvalidExpressionValue {
            expression: format!("{name} could not parse '{s}'"),
        })
    }

    fn eval_duration_between(
        &self,
        row: &PlanRow,
        left: &Expr,
        right: &Expr,
        qualifier: Option<&DurationQualifier>,
    ) -> Result<Value, PlanQueryError> {
        let left = self.eval_expr(row, left)?;
        let right = self.eval_expr(row, right)?;

        match qualifier {
            Some(DurationQualifier::YearToMonth) => {
                let months = temporal_year_month_span(&left, &right)?;
                Ok(Value::Duration(months, 0))
            }
            Some(DurationQualifier::DayToSecond) | None => {
                // ISO/IEC 39075 defaults an omitted qualifier to DAY TO SECOND.
                let nanos = temporal_nanos_between(&left, &right)?;
                Ok(Value::Duration(0, nanos))
            }
        }
    }

    fn eval_is_labeled(
        &self,
        row: &PlanRow,
        expr: &Expr,
        label: &LabelExpr,
    ) -> Result<bool, PlanQueryError> {
        let ExprKind::Variable(name) = &expr.kind else {
            return Err(PlanQueryError::UnsupportedExpression {
                expression: format!(
                    "IS LABELED requires a variable expression, got {:?}",
                    expr.kind
                ),
            });
        };
        match row.get(name.as_str()) {
            Some(PlanBinding::Vertex(vertex_id)) => {
                if !self.store.vertex_exists(*vertex_id) {
                    return Ok(false);
                }
                vertex_matches_label_expr(self.store, self.resolved_labels, *vertex_id, label)
            }
            Some(PlanBinding::Value(Value::Null)) => Ok(false),
            Some(
                PlanBinding::Value(_)
                | PlanBinding::Edge(_)
                | PlanBinding::EdgeGroup(_)
                | PlanBinding::VertexGroup(_)
                | PlanBinding::Path(_)
                | PlanBinding::PathGroup(_)
                | PlanBinding::RemoteVertex(_),
            ) => Ok(false),
            None => Err(PlanQueryError::MissingBinding {
                variable: name.clone(),
            }),
        }
    }

    fn eval_property(
        &self,
        row: &PlanRow,
        expr: &Expr,
        property: &str,
    ) -> Result<Value, PlanQueryError> {
        if let ExprKind::Variable(name) = &expr.kind {
            return match row.get(name) {
                Some(PlanBinding::Vertex(vertex_id)) => self
                    .resolved_property_id(property)
                    .and_then(|property_id| self.store.vertex_property(*vertex_id, property_id))
                    .map_or(Ok(Value::Null), Ok),
                Some(PlanBinding::Edge(edge)) => self.read_edge_binding_property(edge, property),
                Some(PlanBinding::EdgeGroup(_)) => Err(PlanQueryError::InvalidExpressionValue {
                    expression: format!(
                        "property access on group edge variable '{name}.{property}' requires element indexing"
                    ),
                }),
                Some(PlanBinding::VertexGroup(_)) => Err(PlanQueryError::InvalidExpressionValue {
                    expression: format!(
                        "property access on group node variable '{name}.{property}' requires element indexing"
                    ),
                }),
                Some(PlanBinding::Value(value)) => Ok(property_from_value(value, property)),
                Some(PlanBinding::Path(pb)) => Ok(record_property(
                    &path_binding_to_value(self.store, &self.element_id_key, pb),
                    property,
                )),
                Some(PlanBinding::PathGroup(_)) => Err(PlanQueryError::InvalidExpressionValue {
                    expression: format!(
                        "property access on group path variable '{name}.{property}' requires element indexing"
                    ),
                }),
                Some(PlanBinding::RemoteVertex(_)) => Ok(Value::Null),
                None => Err(PlanQueryError::MissingBinding {
                    variable: name.clone(),
                }),
            };
        }

        // Indexed access into an edge group (`e[-1].distance`) resolves the element binding and
        // reads its property exactly like a single-edge binding — inline decode first, then the
        // canonical sidecar — rather than through the technical whole-edge record produced for
        // `RETURN e` projection.
        #[cfg(feature = "cypher")]
        if let ExprKind::ListIndex { list, index } = &expr.kind
            && let ExprKind::Variable(name) = &list.kind
            && let Some(PlanBinding::EdgeGroup(edges)) = row.get(name)
        {
            let index_value = self.eval_expr(row, index)?;
            let index = list_index_to_i64(&index_value)?;
            return match edge_group_element_at_index(edges, index) {
                Some(edge) => self.read_edge_binding_property(edge, property),
                None => Ok(Value::Null),
            };
        }

        let value = self.eval_expr(row, expr)?;
        Ok(record_property(&value, property))
    }

    /// Reads one property of a single edge binding: inline decode first (fail-closed on
    /// malformed inline payloads), then the canonical sidecar store. Shared by direct edge
    /// bindings and indexed group elements so both paths decode identically.
    fn read_edge_binding_property(
        &self,
        edge: &EdgeBinding,
        property: &str,
    ) -> Result<Value, PlanQueryError> {
        let property_id = self.resolved_property_id(property);
        if let Some(property_id) = property_id
            && let Some(value) =
                try_read_inline_edge_property(edge, property_id, self.resolved_labels)?
        {
            return Ok(value);
        }
        match property_id {
            None => Ok(Value::Null),
            Some(property_id) => Ok(self
                .store
                .edge_property_at_canonical_handle(
                    edge.resolved_canonical_handle(self.store)?,
                    property_id,
                )
                .unwrap_or(Value::Null)),
        }
    }

    /// Evaluates `Compare` when one operand is a direct property access on an edge-group
    /// binding (`e.prop`, quantified-path variable): every hop must satisfy the predicate.
    /// Returns `Ok(None)` when neither operand has that shape or the variable is not bound to
    /// an edge group, deferring to generic evaluation. Quantified paths bind at least one hop,
    /// so groups are non-empty in practice; an empty group is vacuously true.
    fn eval_group_edge_property_compare(
        &self,
        row: &PlanRow,
        left: &Expr,
        op: CmpOp,
        right: &Expr,
    ) -> Result<Option<bool>, PlanQueryError> {
        let (edges, property, other, flipped) =
            match (group_property_operand(left), group_property_operand(right)) {
                (Some((name, property)), None) => match row.get(name) {
                    Some(PlanBinding::EdgeGroup(edges)) => (edges, property, right, false),
                    _ => return Ok(None),
                },
                (None, Some((name, property))) => match row.get(name) {
                    Some(PlanBinding::EdgeGroup(edges)) => (edges, property, left, true),
                    _ => return Ok(None),
                },
                _ => return Ok(None),
            };
        let other_value = self.eval_expr(row, other)?;
        let cmp_op = if flipped { mirror_cmp_op(op) } else { op };
        for edge in edges.iter() {
            let hop_value = self.read_edge_binding_property(edge, property)?;
            let holds = matches!(
                eval_compare_expr(hop_value, cmp_op, other_value.clone())
                    .map_err(PlanQueryError::from)?,
                Value::Bool(true)
            );
            if !holds {
                return Ok(Some(false));
            }
        }
        Ok(Some(true))
    }

    fn eval_element_id(&self, row: &PlanRow, expr: &Expr) -> Result<Value, PlanQueryError> {
        if let ExprKind::Variable(name) = &expr.kind {
            return match row.get(name) {
                Some(PlanBinding::Vertex(vertex_id)) => Ok(Value::Bytes(vertex_element_id_bytes(
                    self.store,
                    &self.element_id_key,
                    *vertex_id,
                )?)),
                Some(PlanBinding::RemoteVertex(vertex_id)) => Ok(Value::Bytes(
                    GraphPathVertexId::from_global(&self.element_id_key, *vertex_id)
                        .to_bytes()
                        .to_vec(),
                )),
                Some(PlanBinding::Edge(edge)) => Ok(Value::Bytes(edge_element_id_bytes(
                    &self.element_id_key,
                    local_shard_id(self.store),
                    edge.handle.owner_vertex_id,
                    catalog_label_from_lara(edge.handle.label_id),
                    EdgeSlotIndex::from_raw(edge.handle.slot_index.raw()),
                )?)),
                // A quantified-path variable binds the whole hop trail; its element ids form
                // a list in traversal order (empty group → empty list at min=0). Each entry
                // uses the identical encoding as the singleton edge arm.
                Some(PlanBinding::EdgeGroup(edges)) => {
                    let shard_id = local_shard_id(self.store);
                    let hops = edges
                        .iter()
                        .map(|edge| {
                            edge_element_id_bytes(
                                &self.element_id_key,
                                shard_id,
                                edge.handle.owner_vertex_id,
                                catalog_label_from_lara(edge.handle.label_id),
                                EdgeSlotIndex::from_raw(edge.handle.slot_index.raw()),
                            )
                            .map(Value::Bytes)
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    Ok(Value::List(hops))
                }
                // Same list semantics for group node variables, preserving the group order.
                Some(PlanBinding::VertexGroup(vertices)) => {
                    let ids = vertices
                        .iter()
                        .map(|vertex_id| {
                            vertex_element_id_bytes(self.store, &self.element_id_key, *vertex_id)
                                .map(Value::Bytes)
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    Ok(Value::List(ids))
                }
                Some(PlanBinding::PathGroup(_)) => Err(PlanQueryError::InvalidExpressionValue {
                    expression: format!(
                        "ELEMENT_ID({name}) on a group path variable is not supported: paths \
                         are not elements; use CARDINALITY({name}) or path element access instead"
                    ),
                }),
                Some(PlanBinding::Value(Value::Null)) => Ok(Value::Null),
                Some(binding) => Err(PlanQueryError::InvalidExpressionValue {
                    expression: format!("ELEMENT_ID({name}) for {binding:?}"),
                }),
                None => Err(PlanQueryError::MissingBinding {
                    variable: name.clone(),
                }),
            };
        }

        let value = self.eval_expr(row, expr)?;
        if value == Value::Null {
            Ok(Value::Null)
        } else {
            Err(PlanQueryError::InvalidExpressionValue {
                expression: format!("ELEMENT_ID({:?})", expr.kind),
            })
        }
    }

    /// Resolve the GQL label list of a vertex variable binding.
    ///
    /// Returns `(Value::List, ...)` of label values for `labels()`, or `Value::Null` for a null
    /// binding. Errors for non-vertex bindings.
    #[cfg(feature = "cypher")]
    fn vertex_label_values(&self, row: &PlanRow, expr: &Expr) -> Result<Value, PlanQueryError> {
        let ExprKind::Variable(var_name) = &expr.kind else {
            return Err(PlanQueryError::InvalidExpressionValue {
                expression: format!(
                    "label function argument must be a single variable, got {:?}",
                    expr.kind
                ),
            });
        };
        let binding = row
            .get(var_name.as_str())
            .ok_or_else(|| PlanQueryError::MissingBinding {
                variable: var_name.clone(),
            })?;
        match binding {
            PlanBinding::Vertex(vertex_id) => {
                self.store
                    .vertex_exists(*vertex_id)
                    .then_some(())
                    .ok_or_else(|| PlanQueryError::MissingBinding {
                        variable: format!("vertex {vertex_id:?}"),
                    })?;
                Ok(Value::List(
                    self.store
                        .vertex_label_gql_list(*vertex_id, self.resolved_labels),
                ))
            }
            PlanBinding::Value(Value::Null) => Ok(Value::Null),
            other => Err(PlanQueryError::InvalidExpressionValue {
                expression: format!("label function({var_name}) for {other:?}"),
            }),
        }
    }

    /// Evaluate the GQL `labels()` runtime function (a dedicated [`ExprKind::Labels`] variant).
    #[cfg(feature = "cypher")]
    fn eval_labels(&self, row: &PlanRow, expr: &Expr) -> Result<Value, PlanQueryError> {
        self.vertex_label_values(row, expr)
    }

    /// Evaluate the GQL `label()` runtime function — the single-label variant.
    ///
    /// Returns the single vertex label as `Value::Text`, `Value::Null` for a null binding, or an
    /// `InvalidExpressionValue` error when the vertex has zero or multiple labels.
    #[cfg(feature = "cypher")]
    fn eval_single_label(&self, row: &PlanRow, expr: &Expr) -> Result<Value, PlanQueryError> {
        match self.vertex_label_values(row, expr)? {
            Value::Null => Ok(Value::Null),
            Value::List(items) => match items.as_slice() {
                [Value::Text(single)] => Ok(Value::Text(single.clone())),
                _ => Err(PlanQueryError::InvalidExpressionValue {
                    expression: format!(
                        "label() requires a vertex with exactly one label, got {items:?}"
                    ),
                }),
            },
            other => Err(PlanQueryError::InvalidExpressionValue {
                expression: format!("label() for unexpected value {other:?}"),
            }),
        }
    }

    /// Evaluate a [`CypherFunction`] call. `keys` and `properties` of a bound vertex or edge read
    /// its properties, not the record the element evaluates to.
    #[cfg(feature = "cypher")]
    fn eval_cypher_function(
        &self,
        row: &PlanRow,
        function: CypherFunction,
        args: &[Expr],
    ) -> Result<Value, PlanQueryError> {
        let reads_properties =
            matches!(function, CypherFunction::Keys | CypherFunction::Properties);
        let values = args
            .iter()
            .map(|arg| match (reads_properties, &arg.kind) {
                (true, ExprKind::Variable(name)) => self.element_properties(row, name),
                _ => self.eval_expr(row, arg),
            })
            .collect::<Result<Vec<_>, _>>()?;
        eval_cypher_function(function, values).map_err(|error| {
            PlanQueryError::InvalidExpressionValue {
                expression: error.to_string(),
            }
        })
    }

    /// The properties of the vertex or edge `name` binds, as a record; any other binding's
    /// value.
    #[cfg(feature = "cypher")]
    fn element_properties(&self, row: &PlanRow, name: &str) -> Result<Value, PlanQueryError> {
        let binding = row
            .get(name)
            .ok_or_else(|| PlanQueryError::MissingBinding {
                variable: name.to_owned(),
            })?;
        let fields = match binding {
            PlanBinding::Vertex(vertex_id) => self.store.vertex_property_fields(*vertex_id),
            PlanBinding::Edge(edge) => self.store.edge_property_fields_at_canonical_handle(
                edge.resolved_canonical_handle(self.store)?,
            ),
            other => {
                return binding_to_value(self.store, &self.element_id_key, self.names(), other);
            }
        };
        Ok(self.store.gql_record(fields, self.names().properties))
    }

    /// Evaluate the GQL `type()` runtime function (a [`ExprKind::FunctionCall`]).
    ///
    /// Returns `Ok(None)` when the call is not `type()` (caller should fall through to
    /// [`try_eval_runtime_function_call`]).
    fn eval_element_label_function(
        &self,
        row: &PlanRow,
        name: &ObjectName,
        args: &[Expr],
        distinct: bool,
    ) -> Result<Option<Value>, PlanQueryError> {
        let Some(fname) = name.parts.last() else {
            return Ok(None);
        };
        if !fname.as_str().eq_ignore_ascii_case("type") {
            return Ok(None);
        }
        if distinct {
            return Err(PlanQueryError::InvalidExpressionValue {
                expression: "type() does not support DISTINCT".to_owned(),
            });
        }
        if args.len() != 1 {
            return Err(PlanQueryError::InvalidExpressionValue {
                expression: format!("type() expects exactly one argument, got {}", args.len()),
            });
        }
        let ExprKind::Variable(var_name) = &args[0].kind else {
            return Err(PlanQueryError::InvalidExpressionValue {
                expression: format!(
                    "type() argument must be a single variable, got {:?}",
                    args[0].kind
                ),
            });
        };
        let binding = row
            .get(var_name.as_str())
            .ok_or_else(|| PlanQueryError::MissingBinding {
                variable: var_name.clone(),
            })?;
        let value = match binding {
            PlanBinding::Edge(edge) => self.edge_label_name(edge)?,
            PlanBinding::Value(Value::Null) => Value::Null,
            other => {
                return Err(PlanQueryError::InvalidExpressionValue {
                    expression: format!("type({var_name}) for {other:?}"),
                });
            }
        };
        Ok(Some(value))
    }

    /// Resolve the GQL label name of a single edge binding (or `Value::Null` for an unlabeled edge).
    fn edge_label_name(&self, binding: &EdgeBinding) -> Result<Value, PlanQueryError> {
        let (_edge, bucket_label) = self
            .store
            .find_outgoing_edge_with_bucket_label(binding.handle)?
            .ok_or_else(|| PlanQueryError::MissingBinding {
                variable: format!("edge {:?}", binding.handle),
            })?;
        let storage = TaggedEdgeLabelId::from_raw(bucket_label.raw());
        let catalog_id = EdgeLabelId::from_raw(storage.label_index());
        Ok(if catalog_id.raw() == 0 {
            Value::Null
        } else {
            self.resolved_labels
                .and_then(|labels| labels.edge(catalog_id))
                .map_or_else(
                    || Value::Uint64(u64::from(catalog_id.raw())),
                    |entry| Value::Text(entry.name.clone()),
                )
        })
    }
}

impl super::super::aggregate::PlanRowExprEval for QueryExprEvaluator<'_> {
    fn eval_expr_for_row(&self, row: &PlanRow, expr: &Expr) -> Result<Value, PlanQueryError> {
        QueryExprEvaluator::eval_expr(self, row, expr)
    }

    fn eval_sort_key_for_row(&self, row: &PlanRow, expr: &Expr) -> Result<Value, PlanQueryError> {
        eval_sort_expr(self, row, expr)
    }
}

pub(crate) fn project_row(
    evaluator: &QueryExprEvaluator<'_>,
    row: &PlanRow,
    columns: &[ProjectColumn],
) -> Result<PlanRow, PlanQueryError> {
    if columns.is_empty() {
        let mut out = PlanRow::new();
        for (name, binding) in row.iter() {
            let value = binding_to_value(
                evaluator.store,
                &evaluator.element_id_key,
                evaluator.names(),
                binding,
            )?;
            out.introduce(name.to_string(), PlanBinding::Value(value))?;
        }
        return Ok(out);
    }

    // Fast path: `RETURN v` / `RETURN v AS alias` — keep graph bindings so later
    // `value_row` does a single `binding_to_value` (avoids materializing a large
    // `Value::Record` in Project then cloning it again in `execute_plan_query`).
    if columns.len() == 1 {
        let column = &columns[0];
        if let ExprKind::Variable(var_name) = &column.expr.kind {
            let binding =
                row.get(var_name.as_str())
                    .ok_or_else(|| PlanQueryError::MissingBinding {
                        variable: var_name.clone(),
                    })?;
            let name = column
                .alias
                .as_ref()
                .map_or_else(|| var_name.clone(), Str::to_string);
            if column.alias.is_none()
                && row.is_singleton_binding(var_name.as_str())
                && let Some(layout) = row.shared_layout()
            {
                return Ok(PlanRow::with_layout_and_binding(
                    layout,
                    var_name.as_str(),
                    binding.clone(),
                ));
            }
            return Ok(PlanRow::single(name, binding.clone()));
        }
    }

    let mut out = PlanRow::new();
    for column in columns {
        let name = column
            .alias
            .as_ref()
            .map_or_else(|| expression_name(&column.expr), Str::to_string);
        // Preserve typed graph bindings when the column is a plain variable
        // reference.  Converting every projected column to Value would lose
        // vertex/edge identity, which breaks chained DML statements that reuse
        // matched elements (e.g. RETURN a NEXT INSERT (a)-[:L]->(b)).
        let binding = if let ExprKind::Variable(var_name) = &column.expr.kind {
            row.get(var_name.as_str())
                .ok_or_else(|| PlanQueryError::MissingBinding {
                    variable: var_name.clone(),
                })?
                .clone()
        } else {
            PlanBinding::Value(evaluator.eval_expr(row, &column.expr)?)
        };
        out.introduce(name, binding)?;
    }
    Ok(out)
}

pub(crate) fn expression_name(expr: &Expr) -> String {
    match &expr.kind {
        ExprKind::Variable(name) => name.clone(),
        ExprKind::PropertyAccess { expr, property } => {
            format!("{}.{}", expression_name(expr), property)
        }
        _ => "expr".to_owned(),
    }
}

/// A row's bindings as GQL values, with its vertices' properties from `properties` (read ahead
/// for many rows).
pub(crate) fn value_row_with(
    store: &GraphStore,
    key: &ElementIdEncodingKey,
    names: ElementNames<'_>,
    row: &PlanRow,
    properties: &VertexProperties,
) -> Result<BTreeMap<String, Value>, PlanQueryError> {
    if row.binding_count() == 1
        && let Some((name, binding)) = row.iter().next()
    {
        let value = binding_to_value_with(store, key, names, binding, properties)?;
        let mut out = BTreeMap::new();
        out.insert(name.to_string(), value);
        return Ok(out);
    }
    row.iter()
        .map(|(name, binding)| {
            binding_to_value_with(store, key, names, binding, properties)
                .map(|value| (name.to_string(), value))
        })
        .collect()
}

/// Vertices below which reading ahead does not pay.
const READ_AHEAD_MIN_VERTICES: usize = 64;

/// The properties records of a batch of rows' vertices, read ahead in one sweep of the property
/// store when the vertices are dense (a node scan's); a vertex not read ahead is read when asked.
/// Each record is taken by the first row that asks for it; a vertex asked for again is read again.
#[derive(Default)]
pub(crate) struct VertexProperties {
    ids: Vec<VertexId>,
    records: RefCell<Vec<Option<Vec<(PropertyId, Value)>>>>,
}

impl VertexProperties {
    /// The records of `vertex_ids`, read ahead when there are enough of them, dense enough, for
    /// one sweep to pay; that is decided before they are sorted. Rows of few or scattered
    /// vertices leave the property store as it is: sorting and probing them cost more than the
    /// sweep would save (`search_join_*`, `expand_mixed_label_hub_50kscan_1kmatch`).
    pub(crate) fn read_ahead(store: &GraphStore, mut vertex_ids: Vec<VertexId>) -> Self {
        let (Some(&first), Some(&last)) = (vertex_ids.iter().min(), vertex_ids.iter().max()) else {
            return Self::default();
        };
        if vertex_ids.len() < READ_AHEAD_MIN_VERTICES
            || !store.vertex_properties_sweep_pays(first, last, vertex_ids.len())
        {
            return Self::default();
        }
        vertex_ids.sort_unstable();
        vertex_ids.dedup();
        match store.vertex_property_fields_swept(&vertex_ids) {
            Some(records) => Self {
                ids: vertex_ids,
                records: RefCell::new(records.into_iter().map(Some).collect()),
            },
            None => Self::default(),
        }
    }

    /// Whether `rows` rows may read ahead at all: enough of them, and a property store deep
    /// enough. Checked before any binding is gathered, which for small results cost more than
    /// a sweep saves (`search_join_*`, `expand_*_24match`).
    pub(crate) fn worth_gathering(store: &GraphStore, rows: usize) -> bool {
        rows >= READ_AHEAD_MIN_VERTICES && store.vertex_properties_deep_enough_to_sweep()
    }

    /// The vertices of `bindings`, at their top level and in groups.
    pub(crate) fn of_bindings<'r>(
        store: &GraphStore,
        bindings: impl IntoIterator<Item = &'r PlanBinding>,
    ) -> Self {
        let mut ids = Vec::new();
        for binding in bindings {
            match binding {
                PlanBinding::Vertex(vertex_id) => ids.push(*vertex_id),
                PlanBinding::VertexGroup(vertices) => ids.extend(vertices.iter().copied()),
                _ => {}
            }
        }
        Self::read_ahead(store, ids)
    }

    /// The properties record of `vertex_id`, named by `names`.
    fn of(&self, store: &GraphStore, vertex_id: VertexId, names: PropertyNames<'_>) -> Value {
        let fields = self
            .ids
            .binary_search(&vertex_id)
            .ok()
            .and_then(|at| self.records.borrow_mut().get_mut(at).and_then(Option::take))
            .unwrap_or_else(|| store.vertex_property_fields(vertex_id));
        store.gql_record(fields, names)
    }
}

/// How a shard names the labels and properties of the elements it hands over: from the
/// Router's tables for the plan, else by number.
#[derive(Clone, Copy, Debug, Default)]
pub struct ElementNames<'a> {
    labels: Option<&'a LabelIndex>,
    properties: PropertyNames<'a>,
}

impl<'a> ElementNames<'a> {
    /// Names from the Router's `labels` and `properties` tables, when it sent them.
    #[must_use]
    pub fn new(labels: Option<&'a LabelIndex>, properties: Option<&'a PropertyIndex>) -> Self {
        Self {
            labels,
            properties: PropertyNames::new(properties),
        }
    }
}

pub(crate) fn binding_to_value(
    store: &GraphStore,
    key: &ElementIdEncodingKey,
    names: ElementNames<'_>,
    binding: &PlanBinding,
) -> Result<Value, PlanQueryError> {
    binding_to_value_with(store, key, names, binding, &VertexProperties::default())
}

/// [`binding_to_value`] with vertex properties read ahead for many rows.
pub(crate) fn binding_to_value_with(
    store: &GraphStore,
    key: &ElementIdEncodingKey,
    names: ElementNames<'_>,
    binding: &PlanBinding,
    properties: &VertexProperties,
) -> Result<Value, PlanQueryError> {
    match binding {
        PlanBinding::Vertex(vertex_id) => vertex_to_value(store, names, *vertex_id, properties),
        PlanBinding::RemoteVertex(vertex_id) => Ok(Value::Record(vec![
            (
                "id".to_owned(),
                Value::Bytes(
                    GraphPathVertexId::from_global(key, *vertex_id)
                        .to_bytes()
                        .to_vec(),
                ),
            ),
            ("remote".to_owned(), Value::Bool(true)),
        ])),
        PlanBinding::Edge(edge) => edge_to_value(store, names, edge.clone()),
        PlanBinding::EdgeGroup(edges) => Ok(Value::List(
            edges
                .iter()
                .cloned()
                .map(|edge| edge_to_value(store, names, edge))
                .collect::<Result<Vec<_>, _>>()?,
        )),
        PlanBinding::VertexGroup(vertices) => Ok(Value::List(
            vertices
                .iter()
                .copied()
                .map(|vertex_id| vertex_to_value(store, names, vertex_id, properties))
                .collect::<Result<Vec<_>, _>>()?,
        )),
        PlanBinding::Value(value) => Ok(value.clone()),
        PlanBinding::Path(pb) => Ok(path_binding_to_value(store, key, pb)),
        PlanBinding::PathGroup(paths) => Ok(Value::List(
            paths
                .iter()
                .map(|pb| path_binding_to_value(store, key, pb))
                .collect(),
        )),
    }
}

fn vertex_to_value(
    store: &GraphStore,
    names: ElementNames<'_>,
    vertex_id: VertexId,
    properties: &VertexProperties,
) -> Result<Value, PlanQueryError> {
    store
        .vertex_exists(vertex_id)
        .then_some(())
        .ok_or_else(|| PlanQueryError::MissingBinding {
            variable: format!("vertex {vertex_id:?}"),
        })?;

    let labels = store.vertex_label_gql_list(vertex_id, names.labels);

    let properties_value = properties.of(store, vertex_id, names.properties);

    Ok(Value::Record(vec![
        ("id".to_owned(), Value::Uint64(u64::from(vertex_id))),
        ("labels".to_owned(), Value::List(labels)),
        ("properties".to_owned(), properties_value),
    ]))
}

fn edge_to_value(
    store: &GraphStore,
    names: ElementNames<'_>,
    binding: EdgeBinding,
) -> Result<Value, PlanQueryError> {
    let handle = binding.handle;
    let (_edge, bucket_label) = store
        .find_outgoing_edge_with_bucket_label(handle)?
        .ok_or_else(|| PlanQueryError::MissingBinding {
            variable: format!("edge {handle:?}"),
        })?;
    let storage = TaggedEdgeLabelId::from_raw(bucket_label.raw());
    let catalog_id = EdgeLabelId::from_raw(storage.label_index());
    Ok(Value::Record(vec![
        (
            "owner_vertex_id".to_owned(),
            Value::Uint64(u64::from(handle.owner_vertex_id)),
        ),
        (
            "edge_slot_index".to_owned(),
            Value::Uint64(u64::from(handle.slot_index.raw())),
        ),
        (
            "inline property bytes".to_owned(),
            Value::Bytes(binding.inline_property_bytes_slice().to_vec()),
        ),
        (
            "label".to_owned(),
            if catalog_id.raw() == 0 {
                Value::Null
            } else {
                names
                    .labels
                    .and_then(|labels| labels.edge(catalog_id))
                    .map_or_else(
                        || Value::Uint64(u64::from(catalog_id.raw())),
                        |entry| Value::Text(entry.name.clone()),
                    )
            },
        ),
        (
            "undirected".to_owned(),
            Value::Bool(storage.is_undirected()),
        ),
        (
            "properties".to_owned(),
            store.gql_record(
                store.edge_property_fields_at_canonical_handle(
                    binding.resolved_canonical_handle(store)?,
                ),
                names.properties,
            ),
        ),
    ]))
}

/// Matches `PropertyAccess(Variable(name), property)` — the only group-property shape the
/// executor defines for filter comparisons; deeper expressions stay fail-closed.
fn group_property_operand(expr: &Expr) -> Option<(&str, &str)> {
    match &expr.kind {
        ExprKind::PropertyAccess {
            expr: inner,
            property,
        } => match &inner.kind {
            ExprKind::Variable(name) => Some((name.as_str(), property.as_str())),
            _ => None,
        },
        _ => None,
    }
}

/// Reverses a comparison so the group-property operand can always sit on the left.
fn mirror_cmp_op(op: CmpOp) -> CmpOp {
    match op {
        CmpOp::Eq | CmpOp::Ne => op,
        CmpOp::Lt => CmpOp::Gt,
        CmpOp::Le => CmpOp::Ge,
        CmpOp::Gt => CmpOp::Lt,
        CmpOp::Ge => CmpOp::Le,
    }
}

fn record_property(value: &Value, property: &str) -> Value {
    match value {
        Value::Record(fields) => fields
            .iter()
            .find(|(name, _)| name == property)
            .map_or(Value::Null, |(_, value)| value.clone()),
        _ => Value::Null,
    }
}

fn property_from_value(value: &Value, property: &str) -> Value {
    match value {
        Value::List(items)
            if !items.is_empty() && items.iter().all(|v| matches!(v, Value::Record(_))) =>
        {
            Value::List(
                items
                    .iter()
                    .map(|item| record_property(item, property))
                    .collect(),
            )
        }
        other => record_property(other, property),
    }
}

/// Compute the calendar-aware span between two matching temporal instant values.
///
/// Operands must be the same kind (`Date`/`Date`, `LocalDateTime`/`LocalDateTime`,
/// `ZonedDateTime`/`ZonedDateTime`). Time-only values and mixed types are rejected.
fn temporal_year_month_span(left: &Value, right: &Value) -> Result<i32, PlanQueryError> {
    use leaph_gql::temporal::{date_to_jiff, datetime_to_jiff, zoned_datetime_to_jiff};
    let invalid = || PlanQueryError::InvalidExpressionValue {
        expression: "DURATION_BETWEEN operands must be matching temporal instant types".to_owned(),
    };
    let span = match (left, right) {
        (Value::Date(d1), Value::Date(d2)) => {
            let date1 = date_to_jiff(*d1).ok_or_else(invalid)?;
            let date2 = date_to_jiff(*d2).ok_or_else(invalid)?;
            date1
                .until(
                    jiff::civil::DateDifference::new(date2)
                        .largest(Unit::Year)
                        .smallest(Unit::Month),
                )
                .map_err(|e| PlanQueryError::InvalidExpressionValue {
                    expression: format!("DURATION_BETWEEN date year-month span error: {e}"),
                })?
        }
        (Value::LocalDateTime(s1, n1), Value::LocalDateTime(s2, n2)) => {
            let dt1 = datetime_to_jiff(*s1, *n1).ok_or_else(invalid)?;
            let dt2 = datetime_to_jiff(*s2, *n2).ok_or_else(invalid)?;
            dt1.until(
                jiff::civil::DateTimeDifference::new(dt2)
                    .largest(Unit::Year)
                    .smallest(Unit::Month),
            )
            .map_err(|e| PlanQueryError::InvalidExpressionValue {
                expression: format!("DURATION_BETWEEN local datetime year-month span error: {e}"),
            })?
        }
        (Value::ZonedDateTime(s1, n1, tz1), Value::ZonedDateTime(s2, n2, tz2)) => {
            // Normalize both to UTC fixed-offset so span arithmetic is unambiguous.
            let zdt1 = zoned_datetime_to_jiff(*s1, *n1, *tz1)
                .map(|zdt| {
                    let ts = zdt.timestamp();
                    zoned_datetime_to_jiff(ts.as_second(), ts.subsec_nanosecond() as u32, 0)
                        .expect("UTC zoned datetime is valid")
                })
                .ok_or_else(invalid)?;
            let zdt2 = zoned_datetime_to_jiff(*s2, *n2, *tz2)
                .map(|zdt| {
                    let ts = zdt.timestamp();
                    zoned_datetime_to_jiff(ts.as_second(), ts.subsec_nanosecond() as u32, 0)
                        .expect("UTC zoned datetime is valid")
                })
                .ok_or_else(invalid)?;
            zdt1.until(
                jiff::ZonedDifference::new(&zdt2)
                    .largest(Unit::Year)
                    .smallest(Unit::Month),
            )
            .map_err(|e| PlanQueryError::InvalidExpressionValue {
                expression: format!("DURATION_BETWEEN zoned datetime year-month span error: {e}"),
            })?
        }
        _ => return Err(invalid()),
    };
    Ok(i32::from(span.get_years()) * 12 + span.get_months())
}

fn temporal_nanos_between(left: &Value, right: &Value) -> Result<i64, PlanQueryError> {
    use leaph_gql::temporal::{date_to_jiff, datetime_to_jiff, zoned_datetime_to_jiff};
    let invalid = || PlanQueryError::InvalidExpressionValue {
        expression: "DURATION_BETWEEN operands must be matching temporal instant types".to_owned(),
    };
    let duration = match (left, right) {
        (Value::Date(d1), Value::Date(d2)) => {
            let date1 = date_to_jiff(*d1).ok_or_else(invalid)?;
            let date2 = date_to_jiff(*d2).ok_or_else(invalid)?;
            date1.duration_until(date2)
        }
        (Value::LocalDateTime(s1, n1), Value::LocalDateTime(s2, n2)) => {
            let dt1 = datetime_to_jiff(*s1, *n1).ok_or_else(invalid)?;
            let dt2 = datetime_to_jiff(*s2, *n2).ok_or_else(invalid)?;
            dt1.duration_until(dt2)
        }
        (Value::ZonedDateTime(s1, n1, tz1), Value::ZonedDateTime(s2, n2, tz2)) => {
            // Normalize both to UTC fixed-offset so duration arithmetic is unambiguous.
            let zdt1 = zoned_datetime_to_jiff(*s1, *n1, *tz1)
                .map(|zdt| {
                    let ts = zdt.timestamp();
                    zoned_datetime_to_jiff(ts.as_second(), ts.subsec_nanosecond() as u32, 0)
                        .expect("UTC zoned datetime is valid")
                })
                .ok_or_else(invalid)?;
            let zdt2 = zoned_datetime_to_jiff(*s2, *n2, *tz2)
                .map(|zdt| {
                    let ts = zdt.timestamp();
                    zoned_datetime_to_jiff(ts.as_second(), ts.subsec_nanosecond() as u32, 0)
                        .expect("UTC zoned datetime is valid")
                })
                .ok_or_else(invalid)?;
            zdt1.duration_until(&zdt2)
        }
        _ => return Err(invalid()),
    };
    Ok(duration.as_secs() * 1_000_000_000 + i64::from(duration.subsec_nanos()))
}

/// Answer one vertex label expression.
///
/// A label name the execution cannot resolve is an error, never `false`: "the Router did not
/// resolve this label" is a contract violation, and reporting it as "this vertex does not have the
/// label" makes the whole query return an empty result with no diagnostic - the same shape of
/// defect as evaluating a destination filter after projecting the vertex. The edge-label path
/// already fails closed this way (`resolved_edge_label_id`); this keeps the two symmetric.
fn vertex_matches_label_expr(
    store: &GraphStore,
    resolved_labels: Option<&LabelIndex>,
    vertex_id: VertexId,
    expr: &LabelExpr,
) -> Result<bool, PlanQueryError> {
    match expr {
        LabelExpr::Name(name) => {
            // A present table is authoritative: a name it does not carry is unresolved, not an
            // absence. The fixture fallback applies only when no table was supplied at all, so a
            // test can never mask the production contract.
            let resolved = match resolved_labels {
                Some(labels) => labels.vertex_id(name.as_ref()),
                None => {
                    #[cfg(any(test, feature = "canbench"))]
                    {
                        Some(crate::test_labels::vertex_label_id_for_name(name.as_ref()))
                    }
                    #[cfg(not(any(test, feature = "canbench")))]
                    {
                        None
                    }
                }
            };
            let Some(label_id) = resolved else {
                return Err(PlanQueryError::MissingResolvedLabel {
                    namespace: "node",
                    name: name.clone(),
                });
            };
            Ok(store.vertex_has_label(vertex_id, label_id))
        }
        LabelExpr::Wildcard => Ok(store.vertex_has_any_label(vertex_id)),
        LabelExpr::And(left, right) => {
            Ok(
                vertex_matches_label_expr(store, resolved_labels, vertex_id, left)?
                    && vertex_matches_label_expr(store, resolved_labels, vertex_id, right)?,
            )
        }
        LabelExpr::Or(left, right) => {
            Ok(
                vertex_matches_label_expr(store, resolved_labels, vertex_id, left)?
                    || vertex_matches_label_expr(store, resolved_labels, vertex_id, right)?,
            )
        }
        LabelExpr::Not(inner) => Ok(!vertex_matches_label_expr(
            store,
            resolved_labels,
            vertex_id,
            inner,
        )?),
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::try_read_inline_edge_property;
    use crate::plan::query::executor::eval::record_property;
    use gleaph_graph_kernel::entry::{
        Edge, EdgeInlinePropertyBytes, EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile,
        EdgeLabelId, EdgeSlotIndex, PropertyId,
    };
    use gleaph_graph_kernel::plan_exec::{
        ResolvedEdgeLabel, ResolvedInlineSchema, ResolvedInlineStructField, ResolvedLabelTable,
        ResolvedVertexLabel,
    };
    use half::f16;
    #[cfg(feature = "cypher")]
    use leaph_gql::ast::StringPredicateKind;

    /// A one-slot layout row is not a one-binding row. A row with nothing bound materializes
    /// nothing, and an unbound slot with a binding kept outside the layout, or a bound slot with
    /// another binding beside it, materializes every binding. The single-binding shortcut used to
    /// panic on the empty row and drop a binding from the last.
    #[test]
    fn value_row_with_reads_every_binding_of_a_one_slot_layout_row() {
        use crate::plan::query::executor::PlanBinding;
        use crate::plan::query::row::PlanRow;
        use gleaph_graph_kernel::federation::ElementIdEncodingKey;
        use leaph_gql_planner::BindingLayout;
        use std::rc::Rc;

        let store = GraphStore::new();
        let key = ElementIdEncodingKey::host_test_fixture();
        let properties = super::VertexProperties::default();
        let layout = Rc::new(BindingLayout::single("slot".into()));

        let empty = PlanRow::with_layout(Rc::clone(&layout));
        let values = super::value_row_with(
            &store,
            &key,
            super::ElementNames::default(),
            &empty,
            &properties,
        )
        .expect("values");
        assert!(values.is_empty());

        let mut unbound_slot = PlanRow::with_layout(Rc::clone(&layout));
        unbound_slot
            .introduce("extra".into(), PlanBinding::Value(Value::Int64(1)))
            .expect("introduce");
        let values = super::value_row_with(
            &store,
            &key,
            super::ElementNames::default(),
            &unbound_slot,
            &properties,
        )
        .expect("values");
        assert_eq!(values.get("extra"), Some(&Value::Int64(1)));
        assert_eq!(values.len(), 1);

        let mut bound_slot =
            PlanRow::with_layout_and_binding(layout, "slot", PlanBinding::Value(Value::Int64(2)));
        bound_slot
            .introduce("extra".into(), PlanBinding::Value(Value::Int64(3)))
            .expect("introduce");
        let values = super::value_row_with(
            &store,
            &key,
            super::ElementNames::default(),
            &bound_slot,
            &properties,
        )
        .expect("values");
        assert_eq!(values.get("slot"), Some(&Value::Int64(2)));
        assert_eq!(values.get("extra"), Some(&Value::Int64(3)));
    }

    #[test]
    fn executes_planner_current_timestamp() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["CurrentTimestampProbe"], Vec::<(&str, Value)>::new())
            .expect("insert probe vertex");
        let plan = plan_gql("MATCH (n:CurrentTimestampProbe) RETURN CURRENT_TIMESTAMP AS now");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute current timestamp");
        assert_eq!(result.rows.len(), 1);
        let now = result.rows[0].get("now").expect("now column");
        assert!(
            matches!(now, Value::DateTime(_, _)),
            "expected DateTime, got {now:?}"
        );
    }

    #[test]
    fn executes_planner_current_date() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["CurrentDateProbe"], Vec::<(&str, Value)>::new())
            .expect("insert probe vertex");
        let plan = plan_gql("MATCH (n:CurrentDateProbe) RETURN CURRENT_DATE AS today");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute current date");
        assert_eq!(result.rows.len(), 1);
        let today = result.rows[0].get("today").expect("today column");
        assert!(
            matches!(today, Value::Date(_)),
            "expected Date, got {today:?}"
        );
    }

    #[test]
    fn executes_planner_current_time() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["CurrentTimeProbe"], Vec::<(&str, Value)>::new())
            .expect("insert probe vertex");
        let plan = plan_gql("MATCH (n:CurrentTimeProbe) RETURN CURRENT_TIME AS t");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute current time");
        assert_eq!(result.rows.len(), 1);
        let t = result.rows[0].get("t").expect("t column");
        assert!(
            matches!(t, Value::ZonedTime(_, _)),
            "expected ZonedTime, got {t:?}"
        );
    }

    #[test]
    fn executes_planner_local_timestamp() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["LocalTimestampProbe"], Vec::<(&str, Value)>::new())
            .expect("insert probe vertex");
        let plan = plan_gql("MATCH (n:LocalTimestampProbe) RETURN LOCAL_TIMESTAMP AS now");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute local timestamp");
        assert_eq!(result.rows.len(), 1);
        let now = result.rows[0].get("now").expect("now column");
        assert!(
            matches!(now, Value::LocalDateTime(_, _)),
            "expected LocalDateTime, got {now:?}"
        );
    }

    #[test]
    fn executes_planner_local_time() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["LocalTimeProbe"], Vec::<(&str, Value)>::new())
            .expect("insert probe vertex");
        let plan = plan_gql("MATCH (n:LocalTimeProbe) RETURN LOCAL_TIME AS t");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute local time");
        assert_eq!(result.rows.len(), 1);
        let t = result.rows[0].get("t").expect("t column");
        assert!(
            matches!(t, Value::LocalTime(_)),
            "expected LocalTime, got {t:?}"
        );
    }

    #[test]
    fn executes_planner_date_literal() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["DateLiteralProbe"], Vec::<(&str, Value)>::new())
            .expect("insert probe vertex");
        let plan = plan_gql("MATCH (n:DateLiteralProbe) RETURN DATE '2025-07-13' AS d");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute date literal");
        assert_eq!(result.rows.len(), 1);
        assert_eq!(
            result.rows[0].get("d"),
            Some(&Value::Date(
                leaph_gql::temporal::parse_date("2025-07-13").unwrap()
            ))
        );
    }

    #[test]
    fn executes_planner_time_constructor() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["TimeConstructorProbe"], Vec::<(&str, Value)>::new())
            .expect("insert probe vertex");
        let plan = plan_gql("MATCH (n:TimeConstructorProbe) RETURN TIME '14:30:00.123456789' AS t");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute time constructor");
        assert_eq!(result.rows.len(), 1);
        assert_eq!(
            result.rows[0].get("t"),
            Some(&Value::LocalTime(
                leaph_gql::temporal::parse_time("14:30:00.123456789").unwrap()
            ))
        );
    }

    #[test]
    fn executes_planner_time_function_alias() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["TimeFunctionProbe"], Vec::<(&str, Value)>::new())
            .expect("insert probe vertex");
        let plan = plan_gql("MATCH (n:TimeFunctionProbe) RETURN TIME('14:30:00') AS t");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute time function alias");
        assert_eq!(result.rows.len(), 1);
        assert_eq!(
            result.rows[0].get("t"),
            Some(&Value::LocalTime(
                leaph_gql::temporal::parse_time("14:30:00").unwrap()
            ))
        );
    }

    #[test]
    fn executes_planner_local_time_constructor() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["LocalTimeConstructorProbe"], Vec::<(&str, Value)>::new())
            .expect("insert probe vertex");
        let plan =
            plan_gql("MATCH (n:LocalTimeConstructorProbe) RETURN LOCAL_TIME('14:30:00') AS t");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute local time constructor");
        assert_eq!(result.rows.len(), 1);
        assert_eq!(
            result.rows[0].get("t"),
            Some(&Value::LocalTime(
                leaph_gql::temporal::parse_local_time("14:30:00").unwrap()
            ))
        );
    }

    #[test]
    fn executes_planner_zoned_time_constructor() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["ZonedTimeConstructorProbe"], Vec::<(&str, Value)>::new())
            .expect("insert probe vertex");
        let plan = plan_gql(
            "MATCH (n:ZonedTimeConstructorProbe) RETURN ZONED_TIME('14:30:00+09:00') AS t",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute zoned time constructor");
        assert_eq!(result.rows.len(), 1);
        let (nanos, tz) = leaph_gql::temporal::parse_zoned_time("14:30:00+09:00").unwrap();
        assert_eq!(result.rows[0].get("t"), Some(&Value::ZonedTime(nanos, tz)));
    }

    #[test]
    fn executes_planner_datetime_literal() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["DatetimeLiteralProbe"], Vec::<(&str, Value)>::new())
            .expect("insert probe vertex");
        let plan =
            plan_gql("MATCH (n:DatetimeLiteralProbe) RETURN DATETIME '2025-07-13T14:30:00' AS dt");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute datetime literal");
        assert_eq!(result.rows.len(), 1);
        let (secs, nanos) = leaph_gql::temporal::parse_datetime("2025-07-13T14:30:00").unwrap();
        assert_eq!(
            result.rows[0].get("dt"),
            Some(&Value::DateTime(secs, nanos))
        );
    }

    #[test]
    fn executes_planner_local_datetime_constructor() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(
                ["LocalDatetimeConstructorProbe"],
                Vec::<(&str, Value)>::new(),
            )
            .expect("insert probe vertex");
        let plan = plan_gql(
            "MATCH (n:LocalDatetimeConstructorProbe) RETURN LOCAL_DATETIME('2025-07-13T14:30:00') AS dt",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute local datetime constructor");
        assert_eq!(result.rows.len(), 1);
        let (secs, nanos) =
            leaph_gql::temporal::parse_local_datetime("2025-07-13T14:30:00").unwrap();
        assert_eq!(
            result.rows[0].get("dt"),
            Some(&Value::LocalDateTime(secs, nanos))
        );
    }

    #[test]
    fn executes_planner_zoned_datetime_constructor() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(
                ["ZonedDatetimeConstructorProbe"],
                Vec::<(&str, Value)>::new(),
            )
            .expect("insert probe vertex");
        let plan = plan_gql(
            "MATCH (n:ZonedDatetimeConstructorProbe) RETURN ZONED_DATETIME('2025-07-13T14:30:00+09:00') AS dt",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute zoned datetime constructor");
        assert_eq!(result.rows.len(), 1);
        let (secs, nanos, tz) =
            leaph_gql::temporal::parse_zoned_datetime("2025-07-13T14:30:00+09:00").unwrap();
        assert_eq!(
            result.rows[0].get("dt"),
            Some(&Value::ZonedDateTime(secs, nanos, tz))
        );
    }

    #[test]
    fn executes_planner_timestamp_literal() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["TimestampLiteralProbe"], Vec::<(&str, Value)>::new())
            .expect("insert probe vertex");
        let plan = plan_gql(
            "MATCH (n:TimestampLiteralProbe) RETURN TIMESTAMP '2025-07-13T14:30:00' AS ts",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute timestamp literal");
        assert_eq!(result.rows.len(), 1);
        let (secs, nanos) =
            leaph_gql::temporal::parse_local_datetime("2025-07-13T14:30:00").unwrap();
        assert_eq!(
            result.rows[0].get("ts"),
            Some(&Value::LocalDateTime(secs, nanos))
        );
    }

    #[test]
    fn executes_planner_duration_constructor() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["DurationConstructorProbe"], Vec::<(&str, Value)>::new())
            .expect("insert probe vertex");
        let plan =
            plan_gql("MATCH (n:DurationConstructorProbe) RETURN DURATION 'P1DT2H3M4.5S' AS dur");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute duration constructor");
        assert_eq!(result.rows.len(), 1);
        let (months, nanos) = leaph_gql::temporal::parse_duration("P1DT2H3M4.5S").unwrap();
        assert_eq!(
            result.rows[0].get("dur"),
            Some(&Value::Duration(months, nanos))
        );
    }

    #[test]
    fn executes_planner_duration_between_dates() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["DurationBetweenProbe"], Vec::<(&str, Value)>::new())
            .expect("insert probe vertex");
        let plan = plan_gql(
            "MATCH (n:DurationBetweenProbe) RETURN DURATION_BETWEEN(DATE '2025-01-01', DATE '2025-02-15') AS dur",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute duration between");
        assert_eq!(result.rows.len(), 1);
        // With the default (omitted) qualifier, GQL treats DURATION_BETWEEN as
        // DAY TO SECOND. 2025-01-01 -> 2025-02-15 is 45 days, so months=0 and
        // nanos holds exactly 45 days.
        assert_eq!(
            result.rows[0].get("dur"),
            Some(&Value::Duration(0, 45 * 86_400_000_000_000i64))
        );
    }

    #[test]
    fn executes_planner_duration_between_year_to_month() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(
                ["DurationBetweenYearToMonthProbe"],
                Vec::<(&str, Value)>::new(),
            )
            .expect("insert probe vertex");
        let plan = plan_gql(
            "MATCH (n:DurationBetweenYearToMonthProbe) RETURN DURATION_BETWEEN(DATE '2024-01-01', DATE '2025-07-13') YEAR TO MONTH AS dur",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute duration between year to month");
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].get("dur"), Some(&Value::Duration(18, 0)));
    }

    #[test]
    fn executes_planner_duration_between_day_to_second() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(
                ["DurationBetweenDayToSecondProbe"],
                Vec::<(&str, Value)>::new(),
            )
            .expect("insert probe vertex");
        let plan = plan_gql(
            "MATCH (n:DurationBetweenDayToSecondProbe) RETURN DURATION_BETWEEN(DATE '2025-01-01', DATE '2025-01-03') DAY TO SECOND AS dur",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute duration between day to second");
        assert_eq!(result.rows.len(), 1);
        assert_eq!(
            result.rows[0].get("dur"),
            Some(&Value::Duration(0, 2 * 86_400_000_000_000i64))
        );
    }

    #[test]
    fn executes_planner_duration_between_calendar_month() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(
                ["DurationBetweenCalendarMonthProbe"],
                Vec::<(&str, Value)>::new(),
            )
            .expect("insert probe vertex");
        let plan = plan_gql(
            "MATCH (n:DurationBetweenCalendarMonthProbe) RETURN DURATION_BETWEEN(DATE '2025-01-31', DATE '2025-02-28') YEAR TO MONTH AS dur",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute duration between calendar month");
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].get("dur"), Some(&Value::Duration(1, 0)));
    }

    #[test]
    fn executes_planner_duration_between_local_datetime_day_to_second() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(
                ["DurationBetweenLocalDatetimeProbe"],
                Vec::<(&str, Value)>::new(),
            )
            .expect("insert probe vertex");
        let plan = plan_gql(
            "MATCH (n:DurationBetweenLocalDatetimeProbe) RETURN DURATION_BETWEEN(LOCAL_DATETIME('2025-01-01T10:00:00'), LOCAL_DATETIME('2025-01-02T12:30:45.5')) AS dur",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute duration between local datetime");
        assert_eq!(result.rows.len(), 1);
        // 1 day + 2h 30m 45.5s = 95,445.5 seconds
        assert_eq!(
            result.rows[0].get("dur"),
            Some(&Value::Duration(0, 95_445_500_000_000i64,))
        );
    }

    #[test]
    fn executes_planner_duration_between_rejects_mixed_types() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["DurationBetweenMixedProbe"], Vec::<(&str, Value)>::new())
            .expect("insert probe vertex");
        let plan = plan_gql(
            "MATCH (n:DurationBetweenMixedProbe) RETURN DURATION_BETWEEN(DATE '2025-01-01', DATETIME '2025-01-02T00:00:00') AS dur",
        );
        let err = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect_err("mixed-type DURATION_BETWEEN should fail");
        assert!(
            matches!(err, PlanQueryError::InvalidExpressionValue { .. }),
            "expected InvalidExpressionValue, got {err:?}"
        );
    }

    #[test]
    fn executes_planner_match_return_property() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(
                ["PlannerQueryPersonReturn"],
                [("name", Value::Text("Planner Alice".into()))],
            )
            .expect("insert matching vertex");
        store
            .insert_vertex_named(
                ["PlannerQueryOtherReturn"],
                [("name", Value::Text("Planner Bob".into()))],
            )
            .expect("insert non-matching vertex");
        let plan = plan_gql("MATCH (n:PlannerQueryPersonReturn) RETURN n.name AS name");

        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute planned query");

        assert_eq!(result.rows.len(), 1);
        assert_eq!(
            result.rows[0].get("name"),
            Some(&Value::Text("Planner Alice".into()))
        );
    }

    #[test]
    fn element_id_encoding_uses_per_evaluator_key_not_ambient_state() {
        // ADR 0030 regression. The element-id encoding key (ADR 0019) is owned per execution by
        // `QueryExprEvaluator`, never parked in ambient thread-local state across an `await`. A
        // graph canister can host shards of different logical graphs, so concurrent messages can
        // carry different keys, and on the IC another message runs during any inter-canister
        // `await`. Here we interleave a key-B evaluation between two key-A evaluations: key A's
        // result must be unaffected, and each evaluator must encode with its own key.
        let store = GraphStore::new();
        let vid = store
            .insert_vertex_named(["KeyIsoOwner"], [("k", Value::Int64(1))])
            .expect("insert vertex");
        let parameters = params();
        let mut row = PlanRow::new();
        row.introduce("n".to_owned(), PlanBinding::Vertex(vid))
            .expect("fresh test binding");
        let element_id_expr = Expr::new(ExprKind::ElementId(Box::new(Expr::var("n"))));

        let make = |key: gleaph_graph_kernel::federation::ElementIdEncodingKey| {
            crate::plan::query::executor::context::QueryExprEvaluator {
                store: &store,
                parameters: &parameters,
                aggregate_specs: None,
                caller: None,
                resolved_labels: None,
                resolved_properties: None,
                element_id_key: key,
            }
        };
        let key_a = gleaph_graph_kernel::federation::ElementIdEncodingKey(*b"graph-a-key-0001");
        let key_b = gleaph_graph_kernel::federation::ElementIdEncodingKey(*b"graph-b-key-0002");

        let a1 = make(key_a)
            .eval_expr(&row, &element_id_expr)
            .expect("eval element id under key A");
        let b = make(key_b)
            .eval_expr(&row, &element_id_expr)
            .expect("eval element id under key B");
        let a2 = make(key_a)
            .eval_expr(&row, &element_id_expr)
            .expect("re-eval element id under key A");

        assert_ne!(a1, b, "distinct keys must produce distinct element ids");
        assert_eq!(
            a1, a2,
            "key A result must be stable across an interleaved key B evaluation"
        );
    }

    /// `ELEMENT_ID` over a quantified-path edge group lists one id per hop, in traversal
    /// order, each byte-identical to the singleton-edge encoding of that hop.
    #[test]
    fn element_id_on_edge_group_lists_hop_ids_in_traversal_order() {
        let store = GraphStore::new();
        let a = store
            .insert_vertex_named(["ElemGroupA"], Vec::<(&str, Value)>::new())
            .expect("a");
        let b = store
            .insert_vertex_named(["ElemGroupMid"], Vec::<(&str, Value)>::new())
            .expect("b");
        let c = store
            .insert_vertex_named(["ElemGroupC"], Vec::<(&str, Value)>::new())
            .expect("c");
        let label_id = crate::test_labels::edge_label_id_for_name("ElemGroupRoad");
        let hop_ab = store
            .insert_directed_edge(a, b, Some(label_id))
            .expect("ab");
        let hop_bc = store
            .insert_directed_edge(b, c, Some(label_id))
            .expect("bc");

        let binding = |handle: EdgeHandle| {
            let edge = store
                .find_outgoing_edge_record(handle)
                .expect("edge record lookup")
                .expect("record present");
            EdgeBinding::from_edge(handle, edge)
        };
        let mut row = PlanRow::new();
        row.introduce(
            "e".to_owned(),
            PlanBinding::EdgeGroup([binding(hop_ab), binding(hop_bc)].into()),
        )
        .expect("fresh test binding");

        let key = gleaph_graph_kernel::federation::ElementIdEncodingKey(*b"elem-group-key01");
        let evaluator = crate::plan::query::executor::context::QueryExprEvaluator {
            store: &store,
            parameters: &params(),
            aggregate_specs: None,
            caller: None,
            resolved_labels: None,
            resolved_properties: None,
            element_id_key: key,
        };
        let expr = Expr::new(ExprKind::ElementId(Box::new(Expr::var("e"))));

        let value = evaluator
            .eval_expr(&row, &expr)
            .expect("element id over edge group");

        let hop_id = |handle: EdgeHandle| {
            super::edge_element_id_bytes(
                &key,
                super::local_shard_id(&store),
                handle.owner_vertex_id,
                super::catalog_label_from_lara(handle.label_id),
                EdgeSlotIndex::from_raw(handle.slot_index.raw()),
            )
            .expect("hop element id")
        };
        assert_eq!(
            value,
            Value::List(vec![
                Value::Bytes(hop_id(hop_ab)),
                Value::Bytes(hop_id(hop_bc)),
            ]),
            "ids must list per hop in traversal order with singleton-arm encoding"
        );
    }

    /// `ELEMENT_ID` over a group node variable preserves group order; an empty group yields an
    /// empty list (not NULL, not an error).
    #[test]
    fn element_id_on_vertex_group_preserves_order_and_empty_group_yields_empty_list() {
        let store = GraphStore::new();
        let a = store
            .insert_vertex_named(["NodeGroupA"], Vec::<(&str, Value)>::new())
            .expect("a");
        let b = store
            .insert_vertex_named(["NodeGroupB"], Vec::<(&str, Value)>::new())
            .expect("b");

        let key = gleaph_graph_kernel::federation::ElementIdEncodingKey(*b"node-group-key01");
        let evaluator = crate::plan::query::executor::context::QueryExprEvaluator {
            store: &store,
            parameters: &params(),
            aggregate_specs: None,
            caller: None,
            resolved_labels: None,
            resolved_properties: None,
            element_id_key: key,
        };
        let expr = Expr::new(ExprKind::ElementId(Box::new(Expr::var("g"))));

        let mut populated = PlanRow::new();
        populated
            .introduce("g".to_owned(), PlanBinding::VertexGroup([a, b].into()))
            .expect("fresh test binding");
        let value = evaluator
            .eval_expr(&populated, &expr)
            .expect("element id over vertex group");
        let vertex_id = |vertex: VertexId| {
            Value::Bytes(super::vertex_element_id_bytes(&store, &key, vertex).expect("vertex id"))
        };
        assert_eq!(
            value,
            Value::List(vec![vertex_id(a), vertex_id(b)]),
            "ids must preserve the group order"
        );

        let mut empty = PlanRow::new();
        empty
            .introduce("g".to_owned(), PlanBinding::VertexGroup(Vec::new().into()))
            .expect("fresh test binding");
        let value = evaluator
            .eval_expr(&empty, &expr)
            .expect("element id over empty vertex group");
        assert_eq!(value, Value::List(Vec::new()));
    }

    /// Group PATH variables stay fail-closed: paths are not elements.
    #[test]
    fn element_id_on_path_group_stays_fail_closed_with_guidance() {
        let store = GraphStore::new();
        let mut row = PlanRow::new();
        row.introduce("p".to_owned(), PlanBinding::PathGroup(Vec::new().into()))
            .expect("fresh test binding");

        let key = gleaph_graph_kernel::federation::ElementIdEncodingKey(*b"path-group-key01");
        let evaluator = crate::plan::query::executor::context::QueryExprEvaluator {
            store: &store,
            parameters: &params(),
            aggregate_specs: None,
            caller: None,
            resolved_labels: None,
            resolved_properties: None,
            element_id_key: key,
        };
        let expr = Expr::new(ExprKind::ElementId(Box::new(Expr::var("p"))));

        let err = evaluator
            .eval_expr(&row, &expr)
            .expect_err("path groups must stay rejected");
        let PlanQueryError::InvalidExpressionValue { expression } = err else {
            panic!("expected InvalidExpressionValue, got {err:?}")
        };
        assert!(
            expression.contains("paths are not elements") && expression.contains("CARDINALITY(p)"),
            "error must explain why and point at alternatives: {expression}"
        );
    }

    #[test]
    fn executes_planner_property_filter() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(
                ["PlannerQueryPersonFilter"],
                [
                    ("name", Value::Text("Planner Filter Ada".into())),
                    ("age", Value::Int64(37)),
                ],
            )
            .expect("insert matching vertex");
        store
            .insert_vertex_named(
                ["PlannerQueryPersonFilter"],
                [
                    ("name", Value::Text("Planner Filter Bob".into())),
                    ("age", Value::Int64(12)),
                ],
            )
            .expect("insert non-matching vertex");
        let plan =
            plan_gql("MATCH (n:PlannerQueryPersonFilter) WHERE n.age > 18 RETURN n.name AS name");

        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute planned query");

        assert_eq!(result.rows.len(), 1);
        assert_eq!(
            result.rows[0].get("name"),
            Some(&Value::Text("Planner Filter Ada".into()))
        );
    }

    #[test]
    fn executes_planner_let_binding() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["PlannerQueryLetAge"], [("age", Value::Int64(36))])
            .expect("insert vertex");
        let plan = plan_gql("MATCH (n:PlannerQueryLetAge) LET x = n.age + 1 RETURN x");

        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute planned query");

        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].get("x"), Some(&Value::Int64(37)));
    }

    #[test]
    fn executes_a_let_that_reads_an_earlier_let_statement() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["PlannerQueryLetChain"], [("k", Value::Int64(10))])
            .expect("insert vertex");
        let plan =
            plan_gql("MATCH (n:PlannerQueryLetChain) LET x = n.k + 1 LET y = x * 2 RETURN y");

        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute planned query");

        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].get("y"), Some(&Value::Int64(22)));
    }

    #[test]
    fn executes_planner_standalone_filter() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(
                ["PlannerQueryStandaloneFilter"],
                [
                    ("name", Value::Text("Active Ada".into())),
                    ("active", Value::Bool(true)),
                ],
            )
            .expect("insert matching vertex");
        store
            .insert_vertex_named(
                ["PlannerQueryStandaloneFilter"],
                [
                    ("name", Value::Text("Inactive Bob".into())),
                    ("active", Value::Bool(false)),
                ],
            )
            .expect("insert non-matching vertex");
        let plan = plan_gql(
            "MATCH (n:PlannerQueryStandaloneFilter) FILTER n.active RETURN n.name AS name",
        );

        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute planned query");

        assert_eq!(result.rows.len(), 1);
        assert_eq!(
            result.rows[0].get("name"),
            Some(&Value::Text("Active Ada".into()))
        );
    }

    #[test]
    fn executes_planner_order_by() {
        let store = GraphStore::new();
        for name in ["Planner Sort C", "Planner Sort A", "Planner Sort B"] {
            store
                .insert_vertex_named(["PlannerQuerySort"], [("name", Value::Text(name.into()))])
                .expect("insert vertex");
        }
        let plan = plan_gql("MATCH (n:PlannerQuerySort) RETURN n.name ORDER BY n.name");

        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute planned query");

        assert_eq!(
            text_column(&result, "n.name"),
            vec!["Planner Sort A", "Planner Sort B", "Planner Sort C"]
        );
    }

    #[test]
    fn executes_planner_order_by_limit_topk() {
        let store = GraphStore::new();
        for name in [
            "Planner TopK D",
            "Planner TopK A",
            "Planner TopK C",
            "Planner TopK B",
        ] {
            store
                .insert_vertex_named(["PlannerQueryTopK"], [("name", Value::Text(name.into()))])
                .expect("insert vertex");
        }
        let plan = plan_gql("MATCH (n:PlannerQueryTopK) RETURN n.name ORDER BY n.name LIMIT 2");
        assert!(
            plan.ops()
                .iter()
                .any(|op| matches!(op, PlanOp::TopK { .. }))
        );

        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute planned query");

        assert_eq!(
            text_column(&result, "n.name"),
            vec!["Planner TopK A", "Planner TopK B"]
        );
    }

    #[test]
    fn executes_planner_order_by_record_value() {
        let store = GraphStore::new();
        for (name, rank) in [("Planner Record B", 2), ("Planner Record A", 1)] {
            store
                .insert_vertex_named(
                    ["PlannerQueryRecordSort"],
                    [
                        ("name", Value::Text(name.into())),
                        ("rank", Value::Int64(rank)),
                    ],
                )
                .expect("insert vertex");
        }
        let plan = plan_gql(
            "MATCH (n:PlannerQueryRecordSort) RETURN n.name AS name, {rank: n.rank} AS sort_key ORDER BY sort_key",
        );

        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute planned query");

        assert_eq!(
            text_column(&result, "name"),
            vec!["Planner Record A", "Planner Record B"]
        );
    }

    #[test]
    fn executes_planner_record_equality_independent_of_field_order() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(
                ["PlannerQueryRecordEq"],
                [("a", Value::Int64(1)), ("b", Value::Int64(2))],
            )
            .expect("insert vertex");
        let plan = plan_gql(
            "MATCH (n:PlannerQueryRecordEq) \
             RETURN {b: n.b, a: n.a} = {a: n.a, b: n.b} AS same",
        );

        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute planned query");

        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].get("same"), Some(&Value::Bool(true)));
    }

    #[test]
    fn executes_planner_return_star() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(
                ["PlannerQueryReturnStar"],
                [("name", Value::Text("Planner Star".into()))],
            )
            .expect("insert vertex");
        let plan = plan_gql("MATCH (n:PlannerQueryReturnStar) RETURN *");

        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute planned query");

        assert_eq!(result.rows.len(), 1);
        assert!(matches!(result.rows[0].get("n"), Some(Value::Record(_))));
    }

    #[test]
    fn executes_planner_limit() {
        let store = GraphStore::new();
        for name in ["Planner Limit A", "Planner Limit B"] {
            store
                .insert_vertex_named(["PlannerQueryLimit"], [("name", Value::Text(name.into()))])
                .expect("insert vertex");
        }
        let plan = plan_gql("MATCH (n:PlannerQueryLimit) RETURN n.name LIMIT 1");

        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute planned query");

        assert_eq!(result.rows.len(), 1);
    }

    #[test]
    fn property_filter_keeps_matching_vertices() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(
                ["QueryPersonFilter"],
                [
                    ("name", Value::Text("Filter Ada".into())),
                    ("age", Value::Int64(37)),
                ],
            )
            .expect("insert matching vertex");
        store
            .insert_vertex_named(
                ["QueryPersonFilter"],
                [
                    ("name", Value::Text("Filter Bob".into())),
                    ("age", Value::Int64(12)),
                ],
            )
            .expect("insert non-matching vertex");
        let plan = plan(vec![
            PlanOp::NodeScan {
                variable: "n".into(),
                label: Some("QueryPersonFilter".into()),
                property_projection: None,
            },
            PlanOp::PropertyFilter {
                predicates: vec![Expr::new(ExprKind::Compare {
                    left: Box::new(prop("n", "age")),
                    op: CmpOp::Gt,
                    right: Box::new(Expr::new(ExprKind::Literal(Value::Int64(18)))),
                })],
                stage: 0,
            },
            PlanOp::Project {
                columns: vec![project(prop("n", "name"), "name")],
                distinct: false,
            },
        ]);

        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute query");

        assert_eq!(result.rows.len(), 1);
        assert_eq!(
            result.rows[0].get("name"),
            Some(&Value::Text("Filter Ada".into()))
        );
    }

    /// `lhs IN (elements…)` predicate with optional NOT.
    fn in_list_pred(lhs: Expr, elements: Vec<Expr>, negated: bool) -> Expr {
        Expr::new(ExprKind::InList {
            expr: Box::new(lhs),
            list: elements,
            negated,
        })
    }

    fn literal(value: Value) -> Expr {
        Expr::new(ExprKind::Literal(value))
    }

    fn run_in_list_filter(
        store: &GraphStore,
        predicate: Expr,
    ) -> Result<PlanQueryResult, PlanQueryError> {
        let plan = plan(vec![
            PlanOp::NodeScan {
                variable: "n".into(),
                label: Some("QueryPersonInList".into()),
                property_projection: None,
            },
            PlanOp::PropertyFilter {
                predicates: vec![predicate],
                stage: 0,
            },
            PlanOp::Project {
                columns: vec![project(prop("n", "name"), "name")],
                distinct: false,
            },
        ]);
        store.execute_plan_query(&plan, &params(), GqlExecutionContext::default())
    }

    fn seed_in_list_store() -> GraphStore {
        let store = GraphStore::new();
        store
            .insert_vertex_named(
                ["QueryPersonInList"],
                [
                    ("name", Value::Text("InList Ada".into())),
                    ("age", Value::Int64(37)),
                ],
            )
            .expect("insert matching vertex");
        store
            .insert_vertex_named(
                ["QueryPersonInList"],
                [
                    ("name", Value::Text("InList Bob".into())),
                    ("age", Value::Int64(12)),
                ],
            )
            .expect("insert non-matching vertex");
        // A vertex without the tested property exercises the NULL operand path.
        store
            .insert_vertex_named(
                ["QueryPersonInList"],
                [("name", Value::Text("InList NoAge".into()))],
            )
            .expect("insert null-property vertex");
        store
    }

    #[test]
    fn property_filter_in_list_keeps_only_matching_vertices() {
        let store = seed_in_list_store();
        let result = run_in_list_filter(
            &store,
            in_list_pred(
                prop("n", "age"),
                vec![literal(Value::Int64(12)), literal(Value::Int64(37))],
                false,
            ),
        )
        .expect("in list executes");

        assert_eq!(
            text_column(&result, "name"),
            vec!["InList Ada", "InList Bob"]
        );
    }

    #[test]
    fn property_filter_not_in_list_negates_boolean_outcomes() {
        // NOT IN over a list nobody matches keeps exactly the vertices with a
        // definite (non-NULL) property: false -> true for Ada/Bob, while NoAge's
        // NULL operand stays UNKNOWN under negation and must stay out.
        let store = seed_in_list_store();
        let result = run_in_list_filter(
            &store,
            in_list_pred(prop("n", "age"), vec![literal(Value::Int64(99))], true),
        )
        .expect("not in list executes");

        assert_eq!(
            text_column(&result, "name"),
            vec!["InList Ada", "InList Bob"]
        );

        // Over a list both matching vertices belong to, every negated outcome is
        // FALSE or UNKNOWN — no row survives.
        let store = seed_in_list_store();
        let result = run_in_list_filter(
            &store,
            in_list_pred(
                prop("n", "age"),
                vec![literal(Value::Int64(12)), literal(Value::Int64(37))],
                true,
            ),
        )
        .expect("not in list executes");
        assert!(
            result.rows.is_empty(),
            "NOT IN must drop matches and keep UNKNOWN out, got {:?}",
            result.rows
        );
    }

    #[test]
    fn in_list_with_null_element_keeps_unknown_rows_out() {
        // age = 9 IN (5, NULL) is UNKNOWN (dropped), not FALSE-kept by negation:
        // NOT IN over the same list is UNKNOWN too and stays dropped.
        for negated in [false, true] {
            let store = seed_in_list_store();
            let result = run_in_list_filter(
                &store,
                in_list_pred(
                    prop("n", "age"),
                    vec![
                        literal(Value::Int64(5)),
                        literal(Value::Null),
                        literal(Value::Int64(9)),
                    ],
                    negated,
                ),
            )
            .expect("null-element in list executes");
            assert!(
                result.rows.is_empty(),
                "negated={negated} must drop every row under UNKNOWN, got {:?}",
                result.rows
            );
        }
    }

    #[test]
    fn in_list_missing_property_is_null_operand_and_dropped() {
        // A vertex missing the property yields NULL IN (...) → UNKNOWN → dropped;
        // the same holds under NOT IN (UNKNOWN is not TRUE).
        for negated in [false, true] {
            let store = GraphStore::new();
            store
                .insert_vertex_named(
                    ["QueryPersonInList"],
                    [("name", Value::Text("InList NoAge".into()))],
                )
                .expect("insert null-property vertex");
            let result = run_in_list_filter(
                &store,
                in_list_pred(prop("n", "age"), vec![literal(Value::Int64(37))], negated),
            )
            .expect("missing-property in list executes");
            assert!(
                result.rows.is_empty(),
                "negated={negated} NULL operand must stay dropped"
            );
        }
    }

    #[test]
    fn in_list_type_mismatch_fails_closed() {
        let store = seed_in_list_store();
        let err = run_in_list_filter(
            &store,
            in_list_pred(
                prop("n", "age"),
                vec![literal(Value::Text("old".into()))],
                false,
            ),
        )
        .expect_err("type mismatch must fail closed");
        assert!(
            matches!(err, PlanQueryError::ExpressionIncomparableValues),
            "expected incomparable-values error, got {err:?}"
        );
    }

    // ── End-to-end through the cypher dialect (default canister feature set) ──

    #[test]
    fn executes_cypher_in_list_query_end_to_end() {
        let store = seed_in_list_store();
        let plan =
            plan_gql("MATCH (n:QueryPersonInList) WHERE n.age IN [12, 99] RETURN n.name AS name");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute cypher in-list query");
        assert_eq!(text_column(&result, "name"), vec!["InList Bob"]);
    }

    #[test]
    fn executes_cypher_not_in_list_query_end_to_end() {
        // NOT IN [12]: Ada is kept, Bob is dropped, and the NULL-property vertex
        // stays out because NOT UNKNOWN is still not TRUE.
        let store = seed_in_list_store();
        let plan =
            plan_gql("MATCH (n:QueryPersonInList) WHERE n.age NOT IN [12] RETURN n.name AS name");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute cypher not-in query");
        assert_eq!(text_column(&result, "name"), vec!["InList Ada"]);
    }

    #[test]
    fn in_list_evaluates_lhs_and_elements_as_general_expressions() {
        // Both sides are ordinary expressions: `n.age - 25 IN (10 + 2, 7)` keeps
        // only Ada (37 - 25 == 10 + 2); Bob (12 - 25 = -13) matches neither element.
        let store = seed_in_list_store();
        let lhs = Expr::new(ExprKind::BinaryOp {
            left: Box::new(prop("n", "age")),
            op: leaph_gql::ast::BinaryOp::Sub,
            right: Box::new(literal(Value::Int64(25))),
        });
        let element_add = Expr::new(ExprKind::BinaryOp {
            left: Box::new(literal(Value::Int64(10))),
            op: leaph_gql::ast::BinaryOp::Add,
            right: Box::new(literal(Value::Int64(2))),
        });
        let result = run_in_list_filter(
            &store,
            in_list_pred(lhs, vec![element_add, literal(Value::Int64(7))], false),
        )
        .expect("expression in list executes");

        assert_eq!(text_column(&result, "name"), vec!["InList Ada"]);
    }

    #[cfg(feature = "cypher")]
    fn seed_string_predicate_store() -> GraphStore {
        let store = GraphStore::new();
        store
            .insert_vertex_named(
                ["QueryPersonStringPred"],
                [
                    ("name", Value::Text("StrPred Ada Lovelace".into())),
                    ("age", Value::Int64(37)),
                ],
            )
            .expect("insert matching vertex");
        store
            .insert_vertex_named(
                ["QueryPersonStringPred"],
                [
                    ("name", Value::Text("StrPred bob".into())),
                    ("age", Value::Int64(12)),
                ],
            )
            .expect("insert non-matching vertex");
        // A vertex without the tested property exercises the NULL operand path.
        store
            .insert_vertex_named(["QueryPersonStringPred"], [("age", Value::Int64(5))])
            .expect("insert null-name vertex");
        store
    }

    /// `lhs <kind> pattern` predicate with optional NOT and optional ESCAPE.
    #[cfg(feature = "cypher")]
    fn string_pred(lhs: Expr, kind: StringPredicateKind, pattern: Expr, negated: bool) -> Expr {
        Expr::new(ExprKind::StringPredicate {
            expr: Box::new(lhs),
            kind,
            pattern: Box::new(pattern),
            negated,
            escape: None,
        })
    }

    fn run_string_pred_filter(
        store: &GraphStore,
        predicate: Expr,
    ) -> Result<PlanQueryResult, PlanQueryError> {
        let plan = plan(vec![
            PlanOp::NodeScan {
                variable: "n".into(),
                label: Some("QueryPersonStringPred".into()),
                property_projection: None,
            },
            PlanOp::PropertyFilter {
                predicates: vec![predicate],
                stage: 0,
            },
            PlanOp::Project {
                columns: vec![project(prop("n", "name"), "name")],
                distinct: false,
            },
        ]);
        store.execute_plan_query(&plan, &params(), GqlExecutionContext::default())
    }

    #[cfg(feature = "cypher")]
    #[test]
    fn string_predicate_truth_table_through_eval_expr() {
        // Unit truth table over QueryExprEvaluator::eval_expr itself:
        // 5 kinds x {true, false, Null left, Null right} x negated. The same
        // text pair matches every kind and a disjoint pair matches none.
        // (LIKE carries no wildcards here, so it behaves as equality.)
        for kind in [
            StringPredicateKind::StartsWith,
            StringPredicateKind::EndsWith,
            StringPredicateKind::Contains,
            StringPredicateKind::ILike,
            StringPredicateKind::Like,
        ] {
            for (left, right, expected) in [
                (
                    Value::Text("Ada".into()),
                    Value::Text("Ada".into()),
                    Value::Bool(true),
                ),
                (
                    Value::Text("Ada".into()),
                    Value::Text("zzz-never".into()),
                    Value::Bool(false),
                ),
                (Value::Null, Value::Text("Ada".into()), Value::Null),
                (Value::Text("Ada".into()), Value::Null, Value::Null),
            ] {
                let matched = eval_test_expr(string_pred(
                    literal(left.clone()),
                    kind,
                    literal(right.clone()),
                    false,
                ));
                assert_eq!(matched, expected, "{kind:?} {left:?} vs {right:?}");

                let expected_negated = match expected {
                    Value::Bool(b) => Value::Bool(!b),
                    other => other,
                };
                let negated =
                    eval_test_expr(string_pred(literal(left), kind, literal(right), true));
                assert_eq!(negated, expected_negated, "NOT {kind:?}");
            }
        }
    }

    #[cfg(feature = "cypher")]
    #[test]
    fn string_predicate_non_text_operand_fails_closed_in_executor() {
        let err = eval_expr_error_for_test(string_pred(
            prop("n", "age"),
            StringPredicateKind::StartsWith,
            literal(Value::Text("3".into())),
            false,
        ));
        assert!(
            matches!(err, PlanQueryError::ExpressionIncomparableValues),
            "expected incomparable-values error, got {err:?}"
        );
    }

    /// Evaluates `expr` against the shared fixture row shape and returns the error.
    #[cfg(feature = "cypher")]
    fn eval_expr_error_for_test(expr: Expr) -> PlanQueryError {
        let store = seed_string_predicate_store();
        run_string_pred_filter(&store, expr).expect_err("predicate must fail closed")
    }

    #[cfg(feature = "cypher")]
    #[test]
    fn property_filter_string_predicates_keep_only_matching_vertices() {
        // One seed per test: graph storage is thread-local and persists for the
        // whole test, so every case below runs read-only against the same rows.
        let store = seed_string_predicate_store();
        for (kind, pattern, expected) in [
            (
                StringPredicateKind::StartsWith,
                "StrPred Ada",
                vec!["StrPred Ada Lovelace"],
            ),
            (StringPredicateKind::EndsWith, "bob", vec!["StrPred bob"]),
            (
                StringPredicateKind::Contains,
                "Lovelace",
                vec!["StrPred Ada Lovelace"],
            ),
            (
                StringPredicateKind::ILike,
                "STRPRED BOB",
                vec!["StrPred bob"],
            ),
        ] {
            let result = run_string_pred_filter(
                &store,
                string_pred(
                    prop("n", "name"),
                    kind,
                    literal(Value::Text(pattern.into())),
                    false,
                ),
            )
            .unwrap_or_else(|err| panic!("{kind:?} '{pattern}' must execute: {err:?}"));
            assert_eq!(
                text_column(&result, "name"),
                expected,
                "{kind:?} '{pattern}'"
            );
        }
    }

    #[cfg(feature = "cypher")]
    #[test]
    fn property_filter_negated_string_predicate_keeps_null_operands_out() {
        // NOT STARTS WITH 'StrPred Ada': Bob flips to TRUE; the NULL-name vertex
        // stays UNKNOWN under negation and must stay out either way.
        let store = seed_string_predicate_store();
        for (negated, expected) in [
            (false, vec!["StrPred Ada Lovelace"]),
            (true, vec!["StrPred bob"]),
        ] {
            let result = run_string_pred_filter(
                &store,
                string_pred(
                    prop("n", "name"),
                    StringPredicateKind::StartsWith,
                    literal(Value::Text("StrPred Ada".into())),
                    negated,
                ),
            )
            .unwrap_or_else(|err| panic!("negated={negated} must execute: {err:?}"));
            assert_eq!(text_column(&result, "name"), expected, "negated={negated}");
        }
    }

    #[cfg(feature = "cypher")]
    #[test]
    fn string_predicate_null_operand_stays_unknown_and_dropped() {
        // NULL left operand (missing name): only definite outcomes survive —
        // STARTS WITH 'StrPred' keeps both named vertices, its negation keeps
        // none, and the NULL-name vertex stays out either way.
        let store = seed_string_predicate_store();
        let result = run_string_pred_filter(
            &store,
            string_pred(
                prop("n", "name"),
                StringPredicateKind::StartsWith,
                literal(Value::Text("StrPred".into())),
                false,
            ),
        )
        .expect("null-left executes");
        assert_eq!(
            text_column(&result, "name"),
            vec!["StrPred Ada Lovelace", "StrPred bob"]
        );

        let result = run_string_pred_filter(
            &store,
            string_pred(
                prop("n", "name"),
                StringPredicateKind::StartsWith,
                literal(Value::Text("StrPred".into())),
                true,
            ),
        )
        .expect("negated null-left executes");
        assert!(
            result.rows.is_empty(),
            "NOT over UNKNOWN stays UNKNOWN, got {:?}",
            result.rows
        );

        // NULL pattern (missing property on the right) is UNKNOWN and dropped
        // with or without negation.
        for negated in [false, true] {
            let result = run_string_pred_filter(
                &store,
                string_pred(
                    prop("n", "name"),
                    StringPredicateKind::StartsWith,
                    prop("n", "nickname"),
                    negated,
                ),
            )
            .expect("null-pattern executes");
            assert!(
                result.rows.is_empty(),
                "negated={negated} NULL pattern must drop every row"
            );
        }
    }

    #[cfg(feature = "cypher")]
    #[test]
    fn string_predicate_evaluates_pattern_as_general_expression() {
        // The pattern side is an ordinary expression: 'Str' + 'Pred' folds to
        // one Text operand before the predicate runs.
        let store = seed_string_predicate_store();
        let pattern = Expr::new(ExprKind::BinaryOp {
            left: Box::new(literal(Value::Text("Str".into()))),
            op: leaph_gql::ast::BinaryOp::Add,
            right: Box::new(literal(Value::Text("Pred".into()))),
        });
        let result = run_string_pred_filter(
            &store,
            string_pred(
                prop("n", "name"),
                StringPredicateKind::StartsWith,
                pattern,
                false,
            ),
        )
        .expect("expression pattern executes");
        assert_eq!(
            text_column(&result, "name"),
            vec!["StrPred Ada Lovelace", "StrPred bob"]
        );
    }

    // ── End-to-end through the cypher dialect (default canister feature set) ──

    #[cfg(feature = "cypher")]
    #[test]
    fn executes_cypher_starts_with_query_end_to_end() {
        let store = seed_string_predicate_store();
        let plan = plan_gql(
            "MATCH (n:QueryPersonStringPred) WHERE n.name STARTS WITH 'StrPred Ada' RETURN n.name AS name",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute cypher starts-with query");
        assert_eq!(text_column(&result, "name"), vec!["StrPred Ada Lovelace"]);
    }

    #[cfg(feature = "cypher")]
    #[test]
    fn executes_cypher_ends_with_query_end_to_end() {
        let store = seed_string_predicate_store();
        let plan = plan_gql(
            "MATCH (n:QueryPersonStringPred) WHERE n.name ENDS WITH 'bob' RETURN n.name AS name",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute cypher ends-with query");
        assert_eq!(text_column(&result, "name"), vec!["StrPred bob"]);
    }

    #[cfg(feature = "cypher")]
    #[test]
    fn executes_cypher_contains_query_end_to_end() {
        let store = seed_string_predicate_store();
        let plan = plan_gql(
            "MATCH (n:QueryPersonStringPred) WHERE n.name CONTAINS 'Lovelace' RETURN n.name AS name",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute cypher contains query");
        assert_eq!(text_column(&result, "name"), vec!["StrPred Ada Lovelace"]);
    }

    #[cfg(feature = "cypher")]
    #[test]
    fn executes_cypher_ilike_query_end_to_end() {
        let store = seed_string_predicate_store();
        let plan = plan_gql(
            "MATCH (n:QueryPersonStringPred) WHERE n.name ILIKE 'strpred ada lovelace' RETURN n.name AS name",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute cypher ilike query");
        assert_eq!(text_column(&result, "name"), vec!["StrPred Ada Lovelace"]);
    }

    #[cfg(feature = "cypher")]
    #[test]
    fn executes_cypher_like_escape_query_end_to_end() {
        // ESCAPE-clause plumbing parse → plan → execute: an explicit
        // backslash escape behaves like the default, while `#` turns `#%`
        // into a literal `%` (GQL text has no `\%` string escape, so `#`
        // is the ergonomic literal matcher). The NULL-name vertex stays out
        // in all cases.
        let store = seed_string_predicate_store();
        let plan = plan_gql(
            "MATCH (n:QueryPersonStringPred) WHERE n.name LIKE 'StrPred Ada%' ESCAPE '\\\\' RETURN n.name AS name",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute cypher like-escape query");
        assert_eq!(text_column(&result, "name"), vec!["StrPred Ada Lovelace"]);
        // `#%` is a literal percent: no name contains one, so this is empty.
        // (Without the clause, `#` would be an ordinary scalar and the
        // pattern would equally match nothing — the matcher unit tests pin
        // the literal semantics on `%`-bearing data instead.)
        let plan = plan_gql(
            "MATCH (n:QueryPersonStringPred) WHERE n.name LIKE 'StrPred Ada#%' ESCAPE '#' RETURN n.name AS name",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute cypher like-hash-escape query");
        assert!(text_column(&result, "name").is_empty());
    }

    #[cfg(feature = "cypher")]
    #[test]
    fn executes_cypher_not_like_escape_query_end_to_end() {
        // NOT LIKE rides the existing `negated` flag with the escape clause
        // threaded through: nothing contains a literal `%`, so both named
        // vertices survive while the NULL-name vertex stays UNKNOWN (out).
        let store = seed_string_predicate_store();
        let plan = plan_gql(
            "MATCH (n:QueryPersonStringPred) WHERE NOT n.name LIKE 'StrPred Ada#%' ESCAPE '#' RETURN n.name AS name",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute cypher not-like-escape query");
        assert_eq!(
            text_column(&result, "name"),
            vec!["StrPred Ada Lovelace", "StrPred bob"]
        );
    }

    #[cfg(feature = "cypher")]
    #[test]
    fn executes_cypher_not_starts_with_query_end_to_end() {
        // NOT STARTS WITH 'StrPred Ada' keeps only Bob; Ada flips to FALSE and
        // the NULL-name vertex stays UNKNOWN under negation — both stay out.
        let store = seed_string_predicate_store();
        let plan = plan_gql(
            "MATCH (n:QueryPersonStringPred) WHERE NOT n.name STARTS WITH 'StrPred Ada' RETURN n.name AS name",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute cypher not-starts-with query");
        assert_eq!(text_column(&result, "name"), vec!["StrPred bob"]);
    }

    #[test]
    fn sort_orders_projected_scalars_ascending_and_descending() {
        let store = GraphStore::new();
        for name in ["Sort Scalar C", "Sort Scalar A", "Sort Scalar B"] {
            store
                .insert_vertex_named(["QuerySortScalar"], [("name", Value::Text(name.into()))])
                .expect("insert vertex");
        }
        let scan_project = || {
            vec![
                PlanOp::NodeScan {
                    variable: "n".into(),
                    label: Some("QuerySortScalar".into()),
                    property_projection: None,
                },
                PlanOp::Project {
                    columns: vec![project(prop("n", "name"), "name")],
                    distinct: false,
                },
            ]
        };
        let asc = plan(
            scan_project()
                .into_iter()
                .chain([PlanOp::Sort {
                    order_by: order_by(vec![sort_item(var("name"), None, None)]),
                }])
                .collect(),
        );
        let desc = plan(
            scan_project()
                .into_iter()
                .chain([PlanOp::Sort {
                    order_by: order_by(vec![sort_item(
                        var("name"),
                        Some(SortDirection::Desc),
                        None,
                    )]),
                }])
                .collect(),
        );

        let asc_result = store
            .execute_plan_query(&asc, &params(), GqlExecutionContext::default())
            .expect("execute ascending sort");
        let desc_result = store
            .execute_plan_query(&desc, &params(), GqlExecutionContext::default())
            .expect("execute descending sort");

        assert_eq!(
            text_column(&asc_result, "name"),
            vec!["Sort Scalar A", "Sort Scalar B", "Sort Scalar C"]
        );
        assert_eq!(
            text_column(&desc_result, "name"),
            vec!["Sort Scalar C", "Sort Scalar B", "Sort Scalar A"]
        );
    }

    #[test]
    fn sort_orders_multiple_keys() {
        let store = GraphStore::new();
        for (group, name) in [
            (Value::Int64(2), "Multi B"),
            (Value::Int64(1), "Multi B"),
            (Value::Int64(1), "Multi A"),
            (Value::Int64(2), "Multi A"),
        ] {
            store
                .insert_vertex_named(
                    ["QuerySortMulti"],
                    [("group", group), ("name", Value::Text(name.into()))],
                )
                .expect("insert vertex");
        }
        let plan = plan(vec![
            PlanOp::NodeScan {
                variable: "n".into(),
                label: Some("QuerySortMulti".into()),
                property_projection: None,
            },
            PlanOp::Project {
                columns: vec![
                    project(prop("n", "group"), "group"),
                    project(prop("n", "name"), "name"),
                ],
                distinct: false,
            },
            PlanOp::Sort {
                order_by: order_by(vec![
                    sort_item(var("group"), None, None),
                    sort_item(var("name"), Some(SortDirection::Desc), None),
                ]),
            },
        ]);

        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute multi-key sort");

        assert_eq!(
            text_column(&result, "name"),
            vec!["Multi B", "Multi A", "Multi B", "Multi A"]
        );
    }

    #[test]
    fn sort_honors_explicit_null_ordering() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["QuerySortNulls"], Vec::<(&str, Value)>::new())
            .expect("insert null vertex");
        for name in ["Null Ada", "Null Bob"] {
            store
                .insert_vertex_named(["QuerySortNulls"], [("name", Value::Text(name.into()))])
                .expect("insert named vertex");
        }
        let base_ops = || {
            vec![
                PlanOp::NodeScan {
                    variable: "n".into(),
                    label: Some("QuerySortNulls".into()),
                    property_projection: None,
                },
                PlanOp::Project {
                    columns: vec![project(prop("n", "name"), "name")],
                    distinct: false,
                },
            ]
        };
        let nulls_first = plan(
            base_ops()
                .into_iter()
                .chain([PlanOp::Sort {
                    order_by: order_by(vec![sort_item(var("name"), None, Some(NullOrder::First))]),
                }])
                .collect(),
        );
        let nulls_last = plan(
            base_ops()
                .into_iter()
                .chain([PlanOp::Sort {
                    order_by: order_by(vec![sort_item(var("name"), None, Some(NullOrder::Last))]),
                }])
                .collect(),
        );

        let first = store
            .execute_plan_query(&nulls_first, &params(), GqlExecutionContext::default())
            .expect("execute nulls first sort");
        let last = store
            .execute_plan_query(&nulls_last, &params(), GqlExecutionContext::default())
            .expect("execute nulls last sort");

        assert_eq!(first.rows[0].get("name"), Some(&Value::Null));
        assert_eq!(last.rows[2].get("name"), Some(&Value::Null));
    }

    #[test]
    fn sort_rejects_incomparable_keys() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(
                ["QuerySortIncomparable"],
                [("key", Value::Text("x".into()))],
            )
            .expect("insert text vertex");
        store
            .insert_vertex_named(["QuerySortIncomparable"], [("key", Value::Int64(1))])
            .expect("insert int vertex");
        let plan = plan(vec![
            PlanOp::NodeScan {
                variable: "n".into(),
                label: Some("QuerySortIncomparable".into()),
                property_projection: None,
            },
            PlanOp::Project {
                columns: vec![project(prop("n", "key"), "key")],
                distinct: false,
            },
            PlanOp::Sort {
                order_by: order_by(vec![sort_item(var("key"), None, None)]),
            },
        ]);

        let err = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect_err("incomparable keys should fail");

        assert!(matches!(err, PlanQueryError::IncomparableSortValues { .. }));
    }

    #[test]
    fn topk_sorts_then_applies_offset_and_k() {
        let store = GraphStore::new();
        for name in ["TopK D", "TopK A", "TopK C", "TopK B"] {
            store
                .insert_vertex_named(["QueryTopK"], [("name", Value::Text(name.into()))])
                .expect("insert vertex");
        }
        let plan = plan(vec![
            PlanOp::NodeScan {
                variable: "n".into(),
                label: Some("QueryTopK".into()),
                property_projection: None,
            },
            PlanOp::Project {
                columns: vec![project(prop("n", "name"), "name")],
                distinct: false,
            },
            PlanOp::TopK {
                order_by: order_by(vec![sort_item(var("name"), None, None)]),
                k: Expr::new(ExprKind::Literal(Value::Int64(2))),
                offset: Some(Expr::new(ExprKind::Literal(Value::Int64(1)))),
            },
        ]);

        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute topk");

        assert_eq!(text_column(&result, "name"), vec!["TopK B", "TopK C"]);
    }

    #[test]
    fn resolves_parameterized_offset_with_bare_map_key() {
        // The parser stores parameter names with the `$` sigil, while the wire params map is
        // keyed by the bare name; graph-side resolution must strip the sigil (regression for the
        // social demo's `RETURN ... LIMIT 20 OFFSET $offset` prepared queries, which failed with
        // "missing parameter '$offset'").
        let store = GraphStore::new();
        for name in ["Param D", "Param A", "Param C", "Param B"] {
            store
                .insert_vertex_named(["QueryParamOffset"], [("name", Value::Text(name.into()))])
                .expect("insert vertex");
        }
        let plan = plan(vec![
            PlanOp::NodeScan {
                variable: "n".into(),
                label: Some("QueryParamOffset".into()),
                property_projection: None,
            },
            PlanOp::Project {
                columns: vec![project(prop("n", "name"), "name")],
                distinct: false,
            },
            PlanOp::Limit {
                count: Some(Expr::new(ExprKind::Literal(Value::Int64(2)))),
                offset: Some(Expr::new(ExprKind::Parameter("$offset".into()))),
            },
        ]);
        let parameters = BTreeMap::from([("offset".to_owned(), Value::Int64(1))]);
        let result = store
            .execute_plan_query(&plan, &parameters, GqlExecutionContext::default())
            .expect("execute parameterized limit");
        assert_eq!(text_column(&result, "name"), vec!["Param A", "Param C"]);
    }

    #[test]
    fn materialize_and_limit_shape_rows() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(
                ["QueryLimitPerson"],
                [("name", Value::Text("Limit A".into()))],
            )
            .expect("insert first");
        store
            .insert_vertex_named(
                ["QueryLimitPerson"],
                [("name", Value::Text("Limit B".into()))],
            )
            .expect("insert second");
        let plan = plan(vec![
            PlanOp::NodeScan {
                variable: "n".into(),
                label: Some("QueryLimitPerson".into()),
                property_projection: None,
            },
            PlanOp::Project {
                columns: vec![project(prop("n", "name"), "name")],
                distinct: false,
            },
            PlanOp::Materialize {
                columns: vec![],
                distinct: false,
            },
            PlanOp::Limit {
                count: Some(Expr::new(ExprKind::Literal(Value::Int64(1)))),
                offset: None,
            },
        ]);

        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("execute query");

        assert_eq!(result.rows.len(), 1);
        assert_eq!(
            result.rows[0].get("name"),
            Some(&Value::Text("Limit A".into()))
        );
    }

    #[test]
    fn case_searched_skips_untaken_invalid_result() {
        use leaph_gql::ast::WhenClause;
        let expr = Expr::new(ExprKind::CaseSearched {
            when_clauses: vec![WhenClause {
                span: Span::DUMMY,
                condition: Expr::new(ExprKind::Literal(Value::Bool(false))),
                result: Expr::new(ExprKind::Sqrt(Box::new(Expr::new(ExprKind::Literal(
                    Value::Float32(-1.0),
                ))))),
            }],
            else_clause: Some(Box::new(Expr::new(ExprKind::Literal(Value::Float32(1.0))))),
        });
        assert_eq!(eval_test_expr(expr), Value::Float32(1.0));
    }

    #[test]
    fn case_searched_unknown_skips_invalid_then() {
        use leaph_gql::ast::WhenClause;
        let expr = Expr::new(ExprKind::CaseSearched {
            when_clauses: vec![
                WhenClause {
                    span: Span::DUMMY,
                    condition: Expr::new(ExprKind::Literal(Value::Null)),
                    result: Expr::new(ExprKind::Sqrt(Box::new(Expr::new(ExprKind::Literal(
                        Value::Float32(-1.0),
                    ))))),
                },
                WhenClause {
                    span: Span::DUMMY,
                    condition: Expr::new(ExprKind::Literal(Value::Bool(true))),
                    result: Expr::new(ExprKind::Literal(Value::Int32(2))),
                },
            ],
            else_clause: Some(Box::new(Expr::new(ExprKind::Literal(Value::Int32(3))))),
        });
        assert_eq!(eval_test_expr(expr), Value::Int32(2));
    }

    #[test]
    fn case_simple_skips_untaken_invalid_result() {
        use leaph_gql::ast::WhenClause;
        let expr = Expr::new(ExprKind::CaseSimple {
            operand: Box::new(Expr::new(ExprKind::Literal(Value::Int32(0)))),
            when_clauses: vec![WhenClause {
                span: Span::DUMMY,
                condition: Expr::new(ExprKind::Literal(Value::Int32(1))),
                result: Expr::new(ExprKind::Sqrt(Box::new(Expr::new(ExprKind::Literal(
                    Value::Float32(-1.0),
                ))))),
            }],
            else_clause: Some(Box::new(Expr::new(ExprKind::Literal(Value::Int32(2))))),
        });
        assert_eq!(eval_test_expr(expr), Value::Int32(2));
    }

    #[test]
    fn case_searched_unknown_condition_falls_through() {
        use leaph_gql::ast::WhenClause;
        let expr = Expr::new(ExprKind::CaseSearched {
            when_clauses: vec![
                WhenClause {
                    span: Span::DUMMY,
                    condition: Expr::new(ExprKind::Literal(Value::Null)),
                    result: Expr::new(ExprKind::Literal(Value::Int32(1))),
                },
                WhenClause {
                    span: Span::DUMMY,
                    condition: Expr::new(ExprKind::Literal(Value::Bool(true))),
                    result: Expr::new(ExprKind::Literal(Value::Int32(2))),
                },
            ],
            else_clause: Some(Box::new(Expr::new(ExprKind::Literal(Value::Int32(3))))),
        });
        assert_eq!(eval_test_expr(expr), Value::Int32(2));
    }

    #[test]
    fn case_searched_all_unknown_uses_else() {
        use leaph_gql::ast::WhenClause;
        let expr = Expr::new(ExprKind::CaseSearched {
            when_clauses: vec![WhenClause {
                span: Span::DUMMY,
                condition: Expr::new(ExprKind::Literal(Value::Null)),
                result: Expr::new(ExprKind::Literal(Value::Int32(1))),
            }],
            else_clause: Some(Box::new(Expr::new(ExprKind::Literal(Value::Int32(3))))),
        });
        assert_eq!(eval_test_expr(expr), Value::Int32(3));
    }

    #[test]
    fn case_simple_skips_incomparable_when_and_uses_else() {
        use leaph_gql::ast::WhenClause;
        let expr = Expr::new(ExprKind::CaseSimple {
            operand: Box::new(Expr::new(ExprKind::Literal(Value::Int32(1)))),
            when_clauses: vec![WhenClause {
                span: Span::DUMMY,
                condition: Expr::new(ExprKind::Literal(Value::Text("a".into()))),
                result: Expr::new(ExprKind::Literal(Value::Int32(99))),
            }],
            else_clause: Some(Box::new(Expr::new(ExprKind::Literal(Value::Int32(3))))),
        });
        assert_eq!(eval_test_expr(expr), Value::Int32(3));
    }

    fn agg_sum_expr(inner: Expr, distinct: bool) -> Expr {
        Expr::new(ExprKind::Aggregate {
            func: AggregateFunc::Sum,
            expr: Some(Box::new(inner)),
            expr2: None,
            distinct,
            order_by: None,
            filter: None,
        })
    }

    fn agg_min_expr(inner: Expr) -> Expr {
        Expr::new(ExprKind::Aggregate {
            func: AggregateFunc::Min,
            expr: Some(Box::new(inner)),
            expr2: None,
            distinct: false,
            order_by: None,
            filter: None,
        })
    }

    fn agg_max_expr(inner: Expr) -> Expr {
        Expr::new(ExprKind::Aggregate {
            func: AggregateFunc::Max,
            expr: Some(Box::new(inner)),
            expr2: None,
            distinct: false,
            order_by: None,
            filter: None,
        })
    }

    fn agg_avg_expr(inner: Expr) -> Expr {
        Expr::new(ExprKind::Aggregate {
            func: AggregateFunc::Avg,
            expr: Some(Box::new(inner)),
            expr2: None,
            distinct: false,
            order_by: None,
            filter: None,
        })
    }

    #[test]
    fn aggregate_count_star_empty_graph_after_scan() {
        let store = GraphStore::new();
        let plan = plan(vec![
            PlanOp::NodeScan {
                variable: "n".into(),
                label: Some("NoVerticesForAgg".into()),
                property_projection: None,
            },
            PlanOp::Aggregate {
                group_by: Vec::new(),
                aggregates: vec![agg_spec(AggregateFunc::CountStar, None, false, Some("cnt"))],
            },
            PlanOp::Project {
                columns: vec![project(agg_count_star(), "cnt")],
                distinct: false,
            },
        ]);
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("global aggregate on empty match");
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].get("cnt"), Some(&Value::Int64(0)));
    }

    #[test]
    fn aggregate_groups_by_property_and_counts_rows() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["AggGrpLbl"], [("dept", Value::Text("S".into()))])
            .expect("a");
        store
            .insert_vertex_named(["AggGrpLbl"], [("dept", Value::Text("S".into()))])
            .expect("b");
        let plan = plan(vec![
            PlanOp::NodeScan {
                variable: "n".into(),
                label: Some("AggGrpLbl".into()),
                property_projection: None,
            },
            PlanOp::Aggregate {
                group_by: vec![prop("n", "dept")],
                aggregates: vec![agg_spec(AggregateFunc::CountStar, None, false, Some("c"))],
            },
            PlanOp::Project {
                columns: vec![
                    project(prop("n", "dept"), "d"),
                    project(agg_count_star(), "c"),
                ],
                distinct: false,
            },
        ]);
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("grouped");
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].get("d"), Some(&Value::Text("S".into())));
        assert_eq!(result.rows[0].get("c"), Some(&Value::Int64(2)));
    }

    #[test]
    fn aggregate_sum_min_max_avg_numeric_property() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["AggNumLbl"], [("v", Value::Int64(10))])
            .expect("a");
        store
            .insert_vertex_named(["AggNumLbl"], [("v", Value::Int64(20))])
            .expect("b");
        let plan = plan(vec![
            PlanOp::NodeScan {
                variable: "n".into(),
                label: Some("AggNumLbl".into()),
                property_projection: None,
            },
            PlanOp::Aggregate {
                group_by: Vec::new(),
                aggregates: vec![
                    agg_spec(AggregateFunc::Sum, Some(prop("n", "v")), false, Some("s")),
                    agg_spec(AggregateFunc::Min, Some(prop("n", "v")), false, Some("mn")),
                    agg_spec(AggregateFunc::Max, Some(prop("n", "v")), false, Some("mx")),
                    agg_spec(AggregateFunc::Avg, Some(prop("n", "v")), false, Some("a")),
                ],
            },
            PlanOp::Project {
                columns: vec![
                    project(agg_sum_expr(prop("n", "v"), false), "s"),
                    project(agg_min_expr(prop("n", "v")), "mn"),
                    project(agg_max_expr(prop("n", "v")), "mx"),
                    project(agg_avg_expr(prop("n", "v")), "a"),
                ],
                distinct: false,
            },
        ]);
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("agg");
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].get("s"), Some(&Value::Int64(30)));
        assert_eq!(result.rows[0].get("mn"), Some(&Value::Int64(10)));
        assert_eq!(result.rows[0].get("mx"), Some(&Value::Int64(20)));
        assert_eq!(result.rows[0].get("a"), Some(&Value::Int64(15)));
    }

    #[test]
    fn aggregate_count_distinct_property() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["AggDistLbl"], [("k", Value::Int64(1))])
            .expect("a");
        store
            .insert_vertex_named(["AggDistLbl"], [("k", Value::Int64(1))])
            .expect("b");
        let count_distinct = Expr::new(ExprKind::Aggregate {
            func: AggregateFunc::Count,
            expr: Some(Box::new(prop("n", "k"))),
            expr2: None,
            distinct: true,
            order_by: None,
            filter: None,
        });
        let plan = plan(vec![
            PlanOp::NodeScan {
                variable: "n".into(),
                label: Some("AggDistLbl".into()),
                property_projection: None,
            },
            PlanOp::Aggregate {
                group_by: Vec::new(),
                aggregates: vec![agg_spec(
                    AggregateFunc::Count,
                    Some(prop("n", "k")),
                    true,
                    Some("c"),
                )],
            },
            PlanOp::Project {
                columns: vec![project(count_distinct, "c")],
                distinct: false,
            },
        ]);
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("distinct");
        assert_eq!(result.rows[0].get("c"), Some(&Value::Int64(1)));
    }

    #[test]
    fn aggregate_grouped_empty_input_yields_no_rows() {
        let store = GraphStore::new();
        let plan = plan(vec![
            PlanOp::NodeScan {
                variable: "n".into(),
                label: Some("NoSuchAggLbl".into()),
                property_projection: None,
            },
            PlanOp::Aggregate {
                group_by: vec![prop("n", "dept")],
                aggregates: vec![agg_spec(AggregateFunc::CountStar, None, false, Some("c"))],
            },
            PlanOp::Project {
                columns: vec![
                    project(prop("n", "dept"), "d"),
                    project(agg_count_star(), "c"),
                ],
                distinct: false,
            },
        ]);
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("empty groups");
        assert!(result.rows.is_empty());
    }

    #[test]
    fn aggregate_count_star_with_filter_manual_plan() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["FiltAggLbl"], [("ok", Value::Bool(false))])
            .expect("v0");
        store
            .insert_vertex_named(["FiltAggLbl"], [("ok", Value::Bool(true))])
            .expect("v1");
        let filter = Expr::new(ExprKind::Compare {
            left: Box::new(prop("n", "ok")),
            op: CmpOp::Eq,
            right: Box::new(Expr::new(ExprKind::Literal(Value::Bool(true)))),
        });
        let count_star_filtered = Expr::new(ExprKind::Aggregate {
            func: AggregateFunc::CountStar,
            expr: None,
            expr2: None,
            distinct: false,
            order_by: None,
            filter: Some(Box::new(filter.clone())),
        });
        let plan = plan(vec![
            PlanOp::NodeScan {
                variable: "n".into(),
                label: Some("FiltAggLbl".into()),
                property_projection: None,
            },
            PlanOp::Aggregate {
                group_by: vec![],
                aggregates: vec![AggregateSpec {
                    func: AggregateFunc::CountStar,
                    expr: None,
                    expr2: None,
                    distinct: false,
                    filter: Some(filter),
                    order_by: None,
                    alias: Some("c".into()),
                }],
            },
            PlanOp::Project {
                columns: vec![project(count_star_filtered, "c")],
                distinct: false,
            },
        ]);
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("filtered");
        assert_eq!(result.rows[0].get("c"), Some(&Value::Int64(1)));
    }

    #[test]
    fn aggregate_collect_list_manual_plan() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["CollLbl"], [("v", Value::Int64(3))])
            .expect("a");
        store
            .insert_vertex_named(["CollLbl"], [("v", Value::Int64(1))])
            .expect("b");
        let plan = plan(vec![
            PlanOp::NodeScan {
                variable: "n".into(),
                label: Some("CollLbl".into()),
                property_projection: None,
            },
            PlanOp::Aggregate {
                group_by: vec![],
                aggregates: vec![AggregateSpec {
                    func: AggregateFunc::Collect,
                    expr: Some(prop("n", "v")),
                    expr2: None,
                    distinct: false,
                    filter: None,
                    order_by: None,
                    alias: Some("xs".into()),
                }],
            },
            PlanOp::Project {
                columns: vec![project(
                    Expr::new(ExprKind::Aggregate {
                        func: AggregateFunc::Collect,
                        expr: Some(Box::new(prop("n", "v"))),
                        expr2: None,
                        distinct: false,
                        order_by: None,
                        filter: None,
                    }),
                    "xs",
                )],
                distinct: false,
            },
        ]);
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("collect");
        match result.rows[0].get("xs") {
            Some(Value::List(xs)) => {
                assert_eq!(xs.len(), 2);
            }
            other => panic!("expected list: {other:?}"),
        }
    }

    #[test]
    fn aggregate_percentile_cont_manual_plan() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["PctLbl"], [("v", Value::Int64(10))])
            .expect("a");
        store
            .insert_vertex_named(["PctLbl"], [("v", Value::Int64(30))])
            .expect("b");
        let p = Expr::new(ExprKind::Literal(Value::Float64(0.5)));
        let agg = Expr::new(ExprKind::Aggregate {
            func: AggregateFunc::PercentileCont,
            expr: Some(Box::new(prop("n", "v"))),
            expr2: Some(Box::new(p.clone())),
            distinct: false,
            order_by: None,
            filter: None,
        });
        let plan = plan(vec![
            PlanOp::NodeScan {
                variable: "n".into(),
                label: Some("PctLbl".into()),
                property_projection: None,
            },
            PlanOp::Aggregate {
                group_by: vec![],
                aggregates: vec![AggregateSpec {
                    func: AggregateFunc::PercentileCont,
                    expr: Some(prop("n", "v")),
                    expr2: Some(p),
                    distinct: false,
                    filter: None,
                    order_by: None,
                    alias: Some("m".into()),
                }],
            },
            PlanOp::Project {
                columns: vec![project(agg, "m")],
                distinct: false,
            },
        ]);
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("pct");
        match result.rows[0].get("m") {
            Some(Value::Float64(f)) => assert!((f - 20.0).abs() < 1e-9),
            other => panic!("expected float median: {other:?}"),
        }
    }

    #[test]
    fn aggregate_sum_with_expr2_is_rejected() {
        let store = GraphStore::new();
        let plan = plan(vec![PlanOp::Aggregate {
            group_by: Vec::new(),
            aggregates: vec![AggregateSpec {
                func: AggregateFunc::Sum,
                expr: Some(Expr::new(ExprKind::Literal(Value::Int64(1)))),
                expr2: Some(Expr::new(ExprKind::Literal(Value::Int64(2)))),
                distinct: false,
                filter: None,
                order_by: None,
                alias: None,
            }],
        }]);
        let err = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect_err("sum with expr2");
        assert!(
            matches!(err, PlanQueryError::UnsupportedOp(name) if name == "Aggregate.expr2"),
            "{err:?}"
        );
    }

    #[test]
    fn executes_planner_match_return_count_star() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["PlannerAggCntLbl"], Vec::<(&str, Value)>::new())
            .expect("vertex");
        let plan = plan_gql("MATCH (n:PlannerAggCntLbl) RETURN count(*) AS c");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("planner aggregate");
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].get("c"), Some(&Value::Int64(1)));
    }

    #[test]
    fn executes_planner_match_return_count_star_plus_literal() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["PlannerAggPlus"], Vec::<(&str, Value)>::new())
            .expect("v1");
        store
            .insert_vertex_named(["PlannerAggPlus"], Vec::<(&str, Value)>::new())
            .expect("v2");
        let plan = plan_gql("MATCH (n:PlannerAggPlus) RETURN count(*) + 1 AS c");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("nested aggregate expr");
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].get("c"), Some(&Value::Int64(3)));
    }

    #[test]
    fn executes_planner_avg_nested_in_arithmetic() {
        let store = GraphStore::new();
        let _ = store.insert_vertex_named(["PlannerAggAvgArith"], [("x", Value::Int64(10))]);
        let _ = store.insert_vertex_named(["PlannerAggAvgArith"], [("x", Value::Int64(30))]);
        let plan = plan_gql("MATCH (n:PlannerAggAvgArith) RETURN avg(n.x) * 2 AS doubled");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("avg * 2");
        assert_eq!(result.rows.len(), 1);
        match result.rows[0].get("doubled") {
            Some(Value::Float64(f)) => assert!((f - 40.0).abs() < 1e-6),
            Some(Value::Int64(i)) => assert_eq!(*i, 40),
            other => panic!("expected numeric doubled: {other:?}"),
        }
    }

    #[test]
    fn executes_planner_group_by_having_count_filter() {
        let store = GraphStore::new();
        let _ = store.insert_vertex_named(["PlannerHavingK"], [("k", Value::Int64(1))]);
        let _ = store.insert_vertex_named(["PlannerHavingK"], [("k", Value::Int64(1))]);
        let _ = store.insert_vertex_named(["PlannerHavingK"], [("k", Value::Int64(2))]);
        let plan = plan_gql(
            "MATCH (n:PlannerHavingK) RETURN n.k, count(*) AS cnt GROUP BY n.k HAVING count(*) > 1",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("having");
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].get("n.k"), Some(&Value::Int64(1)));
        assert_eq!(result.rows[0].get("cnt"), Some(&Value::Int64(2)));
    }

    #[test]
    fn executes_planner_group_by_having_count_return_alias() {
        let store = GraphStore::new();
        let _ = store.insert_vertex_named(["PlannerHavingK"], [("k", Value::Int64(1))]);
        let _ = store.insert_vertex_named(["PlannerHavingK"], [("k", Value::Int64(1))]);
        let _ = store.insert_vertex_named(["PlannerHavingK"], [("k", Value::Int64(2))]);
        let plan = plan_gql(
            "MATCH (n:PlannerHavingK) RETURN n.k, count(*) AS cnt GROUP BY n.k HAVING cnt > 1",
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("having with return alias");
        assert_eq!(result.rows.len(), 1);
        assert_eq!(result.rows[0].get("n.k"), Some(&Value::Int64(1)));
        assert_eq!(result.rows[0].get("cnt"), Some(&Value::Int64(2)));
    }

    #[test]
    fn executes_planner_collect_list_names() {
        let store = GraphStore::new();
        let _ =
            store.insert_vertex_named(["PlannerAggCollect"], [("name", Value::Text("a".into()))]);
        let _ =
            store.insert_vertex_named(["PlannerAggCollect"], [("name", Value::Text("b".into()))]);
        let plan = plan_gql("MATCH (n:PlannerAggCollect) RETURN COLLECT_LIST(n.name) AS names");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("collect_list");
        assert_eq!(result.rows.len(), 1);
        let list = result.rows[0].get("names").expect("names column");
        let Value::List(items) = list else {
            panic!("expected list, got {list:?}");
        };
        assert_eq!(items.len(), 2);
        let mut texts: Vec<String> = items
            .iter()
            .map(|v| match v {
                Value::Text(t) => t.clone(),
                _ => panic!("expected text in list: {v:?}"),
            })
            .collect();
        texts.sort();
        assert_eq!(texts, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn executes_planner_stddev_pop_two_values() {
        let store = GraphStore::new();
        let _ = store.insert_vertex_named(["PlannerAggStd"], [("v", Value::Int64(1))]);
        let _ = store.insert_vertex_named(["PlannerAggStd"], [("v", Value::Int64(3))]);
        let plan = plan_gql("MATCH (n:PlannerAggStd) RETURN STDDEV_POP(n.v) AS s");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("stddev_pop");
        assert_eq!(result.rows.len(), 1);
        match result.rows[0].get("s") {
            Some(Value::Float64(f)) => assert!((f - 1.0).abs() < 1e-6),
            other => panic!("expected float stddev: {other:?}"),
        }
    }

    #[test]
    fn executes_planner_percentile_cont_planned() {
        let store = GraphStore::new();
        let _ = store.insert_vertex_named(["PlannerAggPct"], [("v", Value::Int64(10))]);
        let _ = store.insert_vertex_named(["PlannerAggPct"], [("v", Value::Int64(20))]);
        let _ = store.insert_vertex_named(["PlannerAggPct"], [("v", Value::Int64(30))]);
        let plan = plan_gql("MATCH (n:PlannerAggPct) RETURN PERCENTILE_CONT(n.v, 0.5) AS m");
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("percentile");
        assert_eq!(result.rows.len(), 1);
        match result.rows[0].get("m") {
            Some(Value::Float64(f)) => assert!((f - 20.0).abs() < 1e-6),
            other => panic!("expected float median: {other:?}"),
        }
    }
    fn inline_edge_binding(inline_property_bytes: &[u8]) -> EdgeBinding {
        let handle = EdgeHandle {
            owner_vertex_id: VertexId::from(1u32),
            label_id: gleaph_graph_kernel::entry::TaggedEdgeLabelId::from_raw(7),
            slot_index: 0.into(),
        };
        let edge = Edge {
            target: gleaph_graph_kernel::entry::VertexRef::local(VertexId::from(2u32)),
            edge_slot_index: EdgeSlotIndex::from_raw(0),
            label_id: 7,
            inline_property: EdgeInlinePropertyBytes::from_slice(inline_property_bytes),
        };
        EdgeBinding::from_edge(handle, edge)
    }

    fn resolved_label_table_with_inline(
        label_id: u16,
        property_id: u16,
        profile: EdgeInlinePropertyProfile,
    ) -> ResolvedLabelTable {
        ResolvedLabelTable {
            vertex: Vec::new(),
            edge: vec![ResolvedEdgeLabel::with_inline_property(
                "Road".to_string(),
                EdgeLabelId::from_raw(label_id),
                profile,
                Some(PropertyId::from_raw(u32::from(property_id))),
            )],
        }
    }

    #[test]
    fn inline_edge_property_read_decodes_f32_inline_property() {
        let binding = inline_edge_binding(&f32::to_le_bytes(3.5));
        let table = resolved_label_table_with_inline(
            7,
            42,
            EdgeInlinePropertyProfile {
                byte_width: 4,
                encoding: EdgeInlinePropertyEncoding::F32,
            },
        );
        let value = try_read_inline_edge_property(
            &binding,
            PropertyId::from_raw(42),
            Some(
                &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                    .expect("labels"),
            ),
        )
        .expect("decode")
        .expect("inline property bytes");
        assert_eq!(value, Value::Float32(3.5));
        // Scalar path still produces the exact value, not a single-field record.
        assert!(!matches!(value, Value::Record(_)));
    }

    #[test]
    fn inline_edge_property_read_returns_none_for_non_inline_property() {
        let binding = inline_edge_binding(&f32::to_le_bytes(3.5));
        let table = resolved_label_table_with_inline(
            7,
            42,
            EdgeInlinePropertyProfile {
                byte_width: 4,
                encoding: EdgeInlinePropertyEncoding::F32,
            },
        );
        let value = try_read_inline_edge_property(
            &binding,
            PropertyId::from_raw(99),
            Some(
                &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                    .expect("labels"),
            ),
        )
        .expect("decode");
        assert_eq!(value, None);
    }

    #[test]
    fn inline_edge_property_read_fails_on_width_mismatch() {
        let binding = inline_edge_binding(&[0u8; 2]);
        let table = resolved_label_table_with_inline(
            7,
            42,
            EdgeInlinePropertyProfile {
                byte_width: 4,
                encoding: EdgeInlinePropertyEncoding::F32,
            },
        );
        let err = try_read_inline_edge_property(
            &binding,
            PropertyId::from_raw(42),
            Some(
                &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                    .expect("labels"),
            ),
        )
        .expect_err("width mismatch");
        assert!(matches!(err, PlanQueryError::InvalidExpressionValue { .. }));
    }

    fn resolved_label_table_with_inline_struct(
        label_id: u16,
        property_id: u16,
        inline_property_width: u16,
        fields: Vec<(String, u16, EdgeInlinePropertyProfile)>,
    ) -> ResolvedLabelTable {
        let schema = ResolvedInlineSchema::Struct {
            property_id: PropertyId::from_raw(u32::from(property_id)),
            fields: fields
                .into_iter()
                .map(|(name, offset, profile)| ResolvedInlineStructField {
                    name,
                    byte_offset: offset,
                    profile,
                })
                .collect(),
        };
        ResolvedLabelTable {
            vertex: Vec::new(),
            edge: vec![ResolvedEdgeLabel::with_inline_schema(
                "Affinity".to_string(),
                EdgeLabelId::from_raw(label_id),
                EdgeInlinePropertyProfile {
                    byte_width: inline_property_width,
                    encoding: EdgeInlinePropertyEncoding::RawBytes,
                },
                Some(schema),
            )],
        }
    }

    #[test]
    fn inline_struct_edge_property_read_decodes_record() {
        let score = 3.5f32.to_le_bytes();
        let confidence = 0.75f32.to_le_bytes();
        let updated_at = 1_700_000_000u64.to_le_bytes();
        let mut inline_property = Vec::with_capacity(16);
        inline_property.extend_from_slice(&score);
        inline_property.extend_from_slice(&confidence);
        inline_property.extend_from_slice(&updated_at);
        let binding = inline_edge_binding(&inline_property);
        let table = resolved_label_table_with_inline_struct(
            7,
            42,
            16,
            vec![
                (
                    "score".to_string(),
                    0,
                    EdgeInlinePropertyProfile {
                        byte_width: 4,
                        encoding: EdgeInlinePropertyEncoding::F32,
                    },
                ),
                (
                    "confidence".to_string(),
                    4,
                    EdgeInlinePropertyProfile {
                        byte_width: 4,
                        encoding: EdgeInlinePropertyEncoding::F32,
                    },
                ),
                (
                    "updated_at".to_string(),
                    8,
                    EdgeInlinePropertyProfile {
                        byte_width: 8,
                        encoding: EdgeInlinePropertyEncoding::RawU64,
                    },
                ),
            ],
        );
        let value = try_read_inline_edge_property(
            &binding,
            PropertyId::from_raw(42),
            Some(
                &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                    .expect("labels"),
            ),
        )
        .expect("decode struct")
        .expect("inline property bytes");
        let Value::Record(fields) = value else {
            panic!("expected Value::Record, got {value:?}");
        };
        assert_eq!(fields.len(), 3);
        assert_eq!(fields[0], ("score".to_string(), Value::Float32(3.5)));
        assert_eq!(fields[1], ("confidence".to_string(), Value::Float32(0.75)));
        assert_eq!(
            fields[2],
            ("updated_at".to_string(), Value::Uint64(1_700_000_000))
        );
    }

    #[test]
    fn inline_struct_edge_property_read_reconstructs_nested_record() {
        let mut inline_property = Vec::new();
        inline_property.extend_from_slice(&3.5f32.to_le_bytes());
        inline_property.extend_from_slice(&7u16.to_le_bytes());
        let binding = inline_edge_binding(&inline_property);
        let table = resolved_label_table_with_inline_struct(
            7,
            42,
            6,
            vec![
                (
                    "score".to_string(),
                    0,
                    EdgeInlinePropertyProfile {
                        byte_width: 4,
                        encoding: EdgeInlinePropertyEncoding::F32,
                    },
                ),
                (
                    "meta.source".to_string(),
                    4,
                    EdgeInlinePropertyProfile {
                        byte_width: 2,
                        encoding: EdgeInlinePropertyEncoding::RawU16,
                    },
                ),
            ],
        );
        let value = try_read_inline_edge_property(
            &binding,
            PropertyId::from_raw(42),
            Some(
                &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                    .expect("labels"),
            ),
        )
        .expect("decode nested struct")
        .expect("inline property bytes");
        assert_eq!(
            value,
            Value::Record(vec![
                ("score".into(), Value::Float32(3.5)),
                (
                    "meta".into(),
                    Value::Record(vec![("source".into(), Value::Uint16(7))]),
                ),
            ])
        );
    }

    #[test]
    fn inline_struct_edge_property_read_unknown_field_becomes_null() {
        let inline_property = Vec::from(7.0f32.to_le_bytes());
        let binding = inline_edge_binding(&inline_property);
        let table = resolved_label_table_with_inline_struct(
            7,
            42,
            4,
            vec![(
                "score".to_string(),
                0,
                EdgeInlinePropertyProfile {
                    byte_width: 4,
                    encoding: EdgeInlinePropertyEncoding::F32,
                },
            )],
        );
        let value = try_read_inline_edge_property(
            &binding,
            PropertyId::from_raw(42),
            Some(
                &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                    .expect("labels"),
            ),
        )
        .expect("decode struct")
        .expect("inline property bytes");
        let Value::Record(ref fields) = value else {
            panic!("expected Value::Record, got {value:?}");
        };
        assert_eq!(fields, &vec![("score".to_string(), Value::Float32(7.0))]);
        assert_eq!(record_property(&value, "unknown"), Value::Null);
    }

    #[test]
    fn inline_struct_edge_property_read_fails_on_malformed_projection() {
        let inline_property = Vec::from(7.0f32.to_le_bytes());
        let binding = inline_edge_binding(&inline_property);
        let table = ResolvedLabelTable {
            vertex: Vec::new(),
            edge: vec![ResolvedEdgeLabel::with_inline_schema(
                "Affinity".to_string(),
                EdgeLabelId::from_raw(7),
                EdgeInlinePropertyProfile {
                    byte_width: 4,
                    encoding: EdgeInlinePropertyEncoding::RawBytes,
                },
                Some(ResolvedInlineSchema::Struct {
                    property_id: PropertyId::from_raw(42),
                    fields: Vec::new(),
                }),
            )],
        };
        let err = try_read_inline_edge_property(
            &binding,
            PropertyId::from_raw(42),
            Some(
                &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                    .expect("labels"),
            ),
        )
        .expect_err("empty struct projection must fail closed");
        assert!(matches!(err, PlanQueryError::InvalidExpressionValue { .. }));
    }

    #[test]
    fn inline_struct_edge_property_read_fails_on_overlapping_fields() {
        let inline_property = [0u8; 8];
        let binding = inline_edge_binding(&inline_property);
        let table = resolved_label_table_with_inline_struct(
            7,
            42,
            8,
            vec![
                (
                    "a".to_string(),
                    0,
                    EdgeInlinePropertyProfile {
                        byte_width: 4,
                        encoding: EdgeInlinePropertyEncoding::F32,
                    },
                ),
                (
                    "b".to_string(),
                    2,
                    EdgeInlinePropertyProfile {
                        byte_width: 4,
                        encoding: EdgeInlinePropertyEncoding::F32,
                    },
                ),
            ],
        );
        let err = try_read_inline_edge_property(
            &binding,
            PropertyId::from_raw(42),
            Some(
                &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                    .expect("labels"),
            ),
        )
        .expect_err("overlapping fields must fail closed");
        assert!(matches!(err, PlanQueryError::InvalidExpressionValue { .. }));
    }

    #[test]
    fn inline_struct_edge_property_read_fails_on_inline_property_width_mismatch() {
        let inline_property = [0u8; 12];
        let binding = inline_edge_binding(&inline_property);
        let table = resolved_label_table_with_inline_struct(
            7,
            42,
            16,
            vec![
                (
                    "a".to_string(),
                    0,
                    EdgeInlinePropertyProfile {
                        byte_width: 8,
                        encoding: EdgeInlinePropertyEncoding::RawU64,
                    },
                ),
                (
                    "b".to_string(),
                    8,
                    EdgeInlinePropertyProfile {
                        byte_width: 8,
                        encoding: EdgeInlinePropertyEncoding::RawU64,
                    },
                ),
            ],
        );
        let err = try_read_inline_edge_property(
            &binding,
            PropertyId::from_raw(42),
            Some(
                &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                    .expect("labels"),
            ),
        )
        .expect_err("inline property byte width mismatch must fail closed");
        assert!(matches!(err, PlanQueryError::InvalidExpressionValue { .. }));
    }

    #[test]
    fn inline_struct_edge_property_read_fails_on_duplicate_field_names() {
        let inline_property = [0u8; 8];
        let binding = inline_edge_binding(&inline_property);
        let table = resolved_label_table_with_inline_struct(
            7,
            42,
            8,
            vec![
                (
                    "a".to_string(),
                    0,
                    EdgeInlinePropertyProfile {
                        byte_width: 4,
                        encoding: EdgeInlinePropertyEncoding::F32,
                    },
                ),
                (
                    "a".to_string(),
                    4,
                    EdgeInlinePropertyProfile {
                        byte_width: 4,
                        encoding: EdgeInlinePropertyEncoding::F32,
                    },
                ),
            ],
        );
        let err = try_read_inline_edge_property(
            &binding,
            PropertyId::from_raw(42),
            Some(
                &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                    .expect("labels"),
            ),
        )
        .expect_err("duplicate field names must fail closed");
        assert!(matches!(err, PlanQueryError::InvalidExpressionValue { .. }));
    }

    #[test]
    fn inline_struct_edge_property_read_decodes_mixed_scalar_types() {
        let mut inline_property = Vec::with_capacity(40);
        inline_property.extend_from_slice(&f16::from_f32(1.5).to_le_bytes()); // 0
        inline_property.extend_from_slice(&2.5f32.to_le_bytes()); // 2
        inline_property.extend_from_slice(&3.5f64.to_le_bytes()); // 6
        inline_property.extend_from_slice(&u128::MAX.to_le_bytes()); // 14
        inline_property.extend_from_slice(&i128::MIN.to_le_bytes()); // 30
        inline_property.extend_from_slice(&[0xef; 32]); // 46..78 FIXED32 (placeholder; we will use 32 bytes)
        assert_eq!(inline_property.len(), 78);
        let binding = inline_edge_binding(&inline_property);
        let table = resolved_label_table_with_inline_struct(
            7,
            42,
            78,
            vec![
                (
                    "f16_col".to_string(),
                    0,
                    EdgeInlinePropertyProfile {
                        byte_width: 2,
                        encoding: EdgeInlinePropertyEncoding::F16,
                    },
                ),
                (
                    "f32_col".to_string(),
                    2,
                    EdgeInlinePropertyProfile {
                        byte_width: 4,
                        encoding: EdgeInlinePropertyEncoding::F32,
                    },
                ),
                (
                    "f64_col".to_string(),
                    6,
                    EdgeInlinePropertyProfile {
                        byte_width: 8,
                        encoding: EdgeInlinePropertyEncoding::F64,
                    },
                ),
                (
                    "u128_col".to_string(),
                    14,
                    EdgeInlinePropertyProfile {
                        byte_width: 16,
                        encoding: EdgeInlinePropertyEncoding::RawU128,
                    },
                ),
                (
                    "i128_col".to_string(),
                    30,
                    EdgeInlinePropertyProfile {
                        byte_width: 16,
                        encoding: EdgeInlinePropertyEncoding::RawI128,
                    },
                ),
                (
                    "fixed_col".to_string(),
                    46,
                    EdgeInlinePropertyProfile {
                        byte_width: 32,
                        encoding: EdgeInlinePropertyEncoding::RawFixed32,
                    },
                ),
            ],
        );
        let value = try_read_inline_edge_property(
            &binding,
            PropertyId::from_raw(42),
            Some(
                &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                    .expect("labels"),
            ),
        )
        .expect("decode mixed struct")
        .expect("inline property bytes");
        let Value::Record(fields) = value else {
            panic!("expected Value::Record, got {value:?}");
        };
        assert_eq!(
            fields[0],
            ("f16_col".to_string(), Value::Float16(f16::from_f32(1.5)))
        );
        assert_eq!(fields[1], ("f32_col".to_string(), Value::Float32(2.5)));
        assert_eq!(fields[2], ("f64_col".to_string(), Value::Float64(3.5)));
        assert_eq!(
            fields[3],
            ("u128_col".to_string(), Value::Uint128(u128::MAX))
        );
        assert_eq!(
            fields[4],
            ("i128_col".to_string(), Value::Int128(i128::MIN))
        );
        assert_eq!(
            fields[5],
            ("fixed_col".to_string(), Value::Bytes(vec![0xef; 32]))
        );
    }

    #[test]
    fn inline_edge_property_read_preserves_f64_width() {
        let binding = inline_edge_binding(&f64::to_le_bytes(1.234_567_89));
        let table = resolved_label_table_with_inline(
            7,
            42,
            EdgeInlinePropertyProfile {
                byte_width: 8,
                encoding: EdgeInlinePropertyEncoding::F64,
            },
        );
        let value = try_read_inline_edge_property(
            &binding,
            PropertyId::from_raw(42),
            Some(
                &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                    .expect("labels"),
            ),
        )
        .expect("decode")
        .expect("inline property bytes");
        assert_eq!(value, Value::Float64(1.234_567_89));
    }

    #[test]
    fn inline_edge_property_read_preserves_signed_integer() {
        let binding = inline_edge_binding(&i64::to_le_bytes(-7));
        let table = resolved_label_table_with_inline(
            7,
            42,
            EdgeInlinePropertyProfile {
                byte_width: 8,
                encoding: EdgeInlinePropertyEncoding::RawI64,
            },
        );
        let value = try_read_inline_edge_property(
            &binding,
            PropertyId::from_raw(42),
            Some(
                &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                    .expect("labels"),
            ),
        )
        .expect("decode")
        .expect("inline property bytes");
        assert_eq!(value, Value::Int64(-7));
    }

    #[test]
    fn inline_edge_property_read_returns_none_for_unnamed_profile() {
        let binding = inline_edge_binding(&[0u8; 4]);
        let table = ResolvedLabelTable {
            vertex: Vec::new(),
            edge: vec![ResolvedEdgeLabel::new(
                "Road".to_string(),
                EdgeLabelId::from_raw(7),
                EdgeInlinePropertyProfile {
                    byte_width: 4,
                    encoding: EdgeInlinePropertyEncoding::RawBytes,
                },
            )],
        };
        let value = try_read_inline_edge_property(
            &binding,
            PropertyId::from_raw(42),
            Some(
                &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                    .expect("labels"),
            ),
        )
        .expect("decode");
        assert_eq!(value, None);
    }

    #[test]
    fn inline_edge_property_read_decodes_f16_inline_property() {
        let binding = inline_edge_binding(&f16::from_f32(1.5).to_le_bytes());
        let table = resolved_label_table_with_inline(
            7,
            42,
            EdgeInlinePropertyProfile {
                byte_width: 2,
                encoding: EdgeInlinePropertyEncoding::F16,
            },
        );
        let value = try_read_inline_edge_property(
            &binding,
            PropertyId::from_raw(42),
            Some(
                &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                    .expect("labels"),
            ),
        )
        .expect("decode")
        .expect("inline property bytes");
        assert_eq!(value, Value::Float16(f16::from_f32(1.5)));
    }

    #[test]
    fn inline_edge_property_read_decodes_u8_inline_property() {
        let binding = inline_edge_binding(&[42u8]);
        let table = resolved_label_table_with_inline(
            7,
            42,
            EdgeInlinePropertyProfile {
                byte_width: 1,
                encoding: EdgeInlinePropertyEncoding::RawU8,
            },
        );
        let value = try_read_inline_edge_property(
            &binding,
            PropertyId::from_raw(42),
            Some(
                &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                    .expect("labels"),
            ),
        )
        .expect("decode")
        .expect("inline property bytes");
        assert_eq!(value, Value::Uint8(42));
    }

    #[test]
    fn inline_edge_property_read_decodes_u16_inline_property() {
        let binding = inline_edge_binding(&u16::to_le_bytes(1000));
        let table = resolved_label_table_with_inline(
            7,
            42,
            EdgeInlinePropertyProfile {
                byte_width: 2,
                encoding: EdgeInlinePropertyEncoding::RawU16,
            },
        );
        let value = try_read_inline_edge_property(
            &binding,
            PropertyId::from_raw(42),
            Some(
                &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                    .expect("labels"),
            ),
        )
        .expect("decode")
        .expect("inline property bytes");
        assert_eq!(value, Value::Uint16(1000));
    }

    #[test]
    fn inline_edge_property_read_decodes_u32_inline_property() {
        let binding = inline_edge_binding(&u32::to_le_bytes(123_456_789));
        let table = resolved_label_table_with_inline(
            7,
            42,
            EdgeInlinePropertyProfile {
                byte_width: 4,
                encoding: EdgeInlinePropertyEncoding::RawU32,
            },
        );
        let value = try_read_inline_edge_property(
            &binding,
            PropertyId::from_raw(42),
            Some(
                &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                    .expect("labels"),
            ),
        )
        .expect("decode")
        .expect("inline property bytes");
        assert_eq!(value, Value::Uint32(123_456_789));
    }

    #[test]
    fn inline_edge_property_read_decodes_u64_inline_property() {
        let binding = inline_edge_binding(&u64::to_le_bytes(u64::MAX));
        let table = resolved_label_table_with_inline(
            7,
            42,
            EdgeInlinePropertyProfile {
                byte_width: 8,
                encoding: EdgeInlinePropertyEncoding::RawU64,
            },
        );
        let value = try_read_inline_edge_property(
            &binding,
            PropertyId::from_raw(42),
            Some(
                &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                    .expect("labels"),
            ),
        )
        .expect("decode")
        .expect("inline property bytes");
        assert_eq!(value, Value::Uint64(u64::MAX));
    }

    #[test]
    fn inline_edge_property_read_decodes_u128_max() {
        let binding = inline_edge_binding(&u128::to_le_bytes(u128::MAX));
        let table = resolved_label_table_with_inline(
            7,
            42,
            EdgeInlinePropertyProfile {
                byte_width: 16,
                encoding: EdgeInlinePropertyEncoding::RawU128,
            },
        );
        let value = try_read_inline_edge_property(
            &binding,
            PropertyId::from_raw(42),
            Some(
                &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                    .expect("labels"),
            ),
        )
        .expect("decode")
        .expect("inline property bytes");
        assert_eq!(value, Value::Uint128(u128::MAX));
    }

    #[test]
    fn inline_edge_property_read_decodes_i8_min() {
        let binding = inline_edge_binding(&i8::to_le_bytes(i8::MIN));
        let table = resolved_label_table_with_inline(
            7,
            42,
            EdgeInlinePropertyProfile {
                byte_width: 1,
                encoding: EdgeInlinePropertyEncoding::RawI8,
            },
        );
        let value = try_read_inline_edge_property(
            &binding,
            PropertyId::from_raw(42),
            Some(
                &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                    .expect("labels"),
            ),
        )
        .expect("decode")
        .expect("inline property bytes");
        assert_eq!(value, Value::Int8(i8::MIN));
    }

    #[test]
    fn inline_edge_property_read_decodes_i16_min() {
        let binding = inline_edge_binding(&i16::to_le_bytes(i16::MIN));
        let table = resolved_label_table_with_inline(
            7,
            42,
            EdgeInlinePropertyProfile {
                byte_width: 2,
                encoding: EdgeInlinePropertyEncoding::RawI16,
            },
        );
        let value = try_read_inline_edge_property(
            &binding,
            PropertyId::from_raw(42),
            Some(
                &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                    .expect("labels"),
            ),
        )
        .expect("decode")
        .expect("inline property bytes");
        assert_eq!(value, Value::Int16(i16::MIN));
    }

    #[test]
    fn inline_edge_property_read_decodes_i32_min() {
        let binding = inline_edge_binding(&i32::to_le_bytes(i32::MIN));
        let table = resolved_label_table_with_inline(
            7,
            42,
            EdgeInlinePropertyProfile {
                byte_width: 4,
                encoding: EdgeInlinePropertyEncoding::RawI32,
            },
        );
        let value = try_read_inline_edge_property(
            &binding,
            PropertyId::from_raw(42),
            Some(
                &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                    .expect("labels"),
            ),
        )
        .expect("decode")
        .expect("inline property bytes");
        assert_eq!(value, Value::Int32(i32::MIN));
    }

    #[test]
    fn inline_edge_property_read_decodes_i64_min() {
        let binding = inline_edge_binding(&i64::to_le_bytes(i64::MIN));
        let table = resolved_label_table_with_inline(
            7,
            42,
            EdgeInlinePropertyProfile {
                byte_width: 8,
                encoding: EdgeInlinePropertyEncoding::RawI64,
            },
        );
        let value = try_read_inline_edge_property(
            &binding,
            PropertyId::from_raw(42),
            Some(
                &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                    .expect("labels"),
            ),
        )
        .expect("decode")
        .expect("inline property bytes");
        assert_eq!(value, Value::Int64(i64::MIN));
    }

    #[test]
    fn inline_edge_property_read_decodes_i128_boundaries() {
        for (raw, expected) in [
            (i128::MIN, Value::Int128(i128::MIN)),
            (i128::MAX, Value::Int128(i128::MAX)),
        ] {
            let binding = inline_edge_binding(&i128::to_le_bytes(raw));
            let table = resolved_label_table_with_inline(
                7,
                42,
                EdgeInlinePropertyProfile {
                    byte_width: 16,
                    encoding: EdgeInlinePropertyEncoding::RawI128,
                },
            );
            let value = try_read_inline_edge_property(
                &binding,
                PropertyId::from_raw(42),
                Some(
                    &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                        .expect("labels"),
                ),
            )
            .expect("decode")
            .expect("inline property bytes");
            assert_eq!(value, expected);
        }
    }

    #[test]
    fn inline_edge_property_read_decodes_fixed32_inline_property() {
        let inline_property = [0xabu8; 32];
        let binding = inline_edge_binding(&inline_property);
        let table = resolved_label_table_with_inline(
            7,
            42,
            EdgeInlinePropertyProfile {
                byte_width: 32,
                encoding: EdgeInlinePropertyEncoding::RawFixed32,
            },
        );
        let value = try_read_inline_edge_property(
            &binding,
            PropertyId::from_raw(42),
            Some(
                &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                    .expect("labels"),
            ),
        )
        .expect("decode")
        .expect("inline property bytes");
        assert_eq!(value, Value::Bytes(inline_property.to_vec()));
    }

    #[test]
    fn inline_edge_property_read_decodes_fixed64_inline_property() {
        let inline_property = [0xcd; 64];
        let binding = inline_edge_binding(&inline_property);
        let table = resolved_label_table_with_inline(
            7,
            42,
            EdgeInlinePropertyProfile {
                byte_width: 64,
                encoding: EdgeInlinePropertyEncoding::RawFixed64,
            },
        );
        let value = try_read_inline_edge_property(
            &binding,
            PropertyId::from_raw(42),
            Some(
                &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                    .expect("labels"),
            ),
        )
        .expect("decode")
        .expect("inline property bytes");
        assert_eq!(value, Value::Bytes(inline_property.to_vec()));
    }

    #[test]
    fn inline_edge_property_read_rejects_width_mismatch_for_integer_encodings() {
        let cases: &[(EdgeInlinePropertyEncoding, u16, &[u8])] = &[
            (EdgeInlinePropertyEncoding::RawU8, 1, &[0u8; 2]),
            (EdgeInlinePropertyEncoding::RawU16, 2, &[0u8; 1]),
            (EdgeInlinePropertyEncoding::RawU32, 4, &[0u8; 2]),
            (EdgeInlinePropertyEncoding::RawU64, 8, &[0u8; 4]),
            (EdgeInlinePropertyEncoding::RawI8, 1, &[0u8; 2]),
            (EdgeInlinePropertyEncoding::RawI16, 2, &[0u8; 1]),
            (EdgeInlinePropertyEncoding::RawI32, 4, &[0u8; 2]),
            (EdgeInlinePropertyEncoding::RawI64, 8, &[0u8; 4]),
        ];
        for (encoding, width, inline_property_bytes) in cases {
            let binding = inline_edge_binding(inline_property_bytes);
            let table = resolved_label_table_with_inline(
                7,
                42,
                EdgeInlinePropertyProfile {
                    byte_width: *width,
                    encoding: encoding.clone(),
                },
            );
            let err = try_read_inline_edge_property(
                &binding,
                PropertyId::from_raw(42),
                Some(
                    &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                        .expect("labels"),
                ),
            )
            .expect_err("width mismatch");
            assert!(
                matches!(err, PlanQueryError::InvalidExpressionValue { .. }),
                "encoding {encoding:?} should fail with width mismatch: {err:?}"
            );
        }
    }

    #[test]
    fn inline_edge_property_read_rejects_width_mismatch_for_128bit_encodings() {
        let cases: &[(EdgeInlinePropertyEncoding, &[u8])] = &[
            (EdgeInlinePropertyEncoding::RawU128, &[0u8; 8]),
            (EdgeInlinePropertyEncoding::RawI128, &[0u8; 8]),
        ];
        for (encoding, inline_property_bytes) in cases {
            let binding = inline_edge_binding(inline_property_bytes);
            let table = resolved_label_table_with_inline(
                7,
                42,
                EdgeInlinePropertyProfile {
                    byte_width: 16,
                    encoding: encoding.clone(),
                },
            );
            let err = try_read_inline_edge_property(
                &binding,
                PropertyId::from_raw(42),
                Some(
                    &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                        .expect("labels"),
                ),
            )
            .expect_err("width mismatch");
            assert!(
                matches!(err, PlanQueryError::InvalidExpressionValue { .. }),
                "encoding {encoding:?} should fail with width mismatch: {err:?}"
            );
        }
    }

    #[test]
    fn inline_edge_property_read_rejects_width_mismatch_for_float_encodings() {
        let cases: &[(EdgeInlinePropertyEncoding, u16, &[u8])] = &[
            (EdgeInlinePropertyEncoding::F16, 2, &[0u8; 1]),
            (EdgeInlinePropertyEncoding::F32, 4, &[0u8; 2]),
            (EdgeInlinePropertyEncoding::F64, 8, &[0u8; 4]),
        ];
        for (encoding, width, inline_property_bytes) in cases {
            let binding = inline_edge_binding(inline_property_bytes);
            let table = resolved_label_table_with_inline(
                7,
                42,
                EdgeInlinePropertyProfile {
                    byte_width: *width,
                    encoding: encoding.clone(),
                },
            );
            let err = try_read_inline_edge_property(
                &binding,
                PropertyId::from_raw(42),
                Some(
                    &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                        .expect("labels"),
                ),
            )
            .expect_err("width mismatch");
            assert!(
                matches!(err, PlanQueryError::InvalidExpressionValue { .. }),
                "encoding {encoding:?} should fail with width mismatch: {err:?}"
            );
        }
    }

    #[test]
    fn inline_edge_property_read_rejects_width_mismatch_for_fixed_encodings() {
        let cases: &[(EdgeInlinePropertyEncoding, u16, &[u8])] = &[
            (EdgeInlinePropertyEncoding::RawFixed32, 32, &[0u8; 16]),
            (EdgeInlinePropertyEncoding::RawFixed64, 64, &[0u8; 32]),
        ];
        for (encoding, width, inline_property_bytes) in cases {
            let binding = inline_edge_binding(inline_property_bytes);
            let table = resolved_label_table_with_inline(
                7,
                42,
                EdgeInlinePropertyProfile {
                    byte_width: *width,
                    encoding: encoding.clone(),
                },
            );
            let err = try_read_inline_edge_property(
                &binding,
                PropertyId::from_raw(42),
                Some(
                    &gleaph_graph_kernel::name_index::LabelIndex::try_from(table.clone())
                        .expect("labels"),
                ),
            )
            .expect_err("width mismatch");
            assert!(
                matches!(err, PlanQueryError::InvalidExpressionValue { .. }),
                "encoding {encoding:?} should fail with width mismatch: {err:?}"
            );
        }
    }

    #[test]
    #[cfg(feature = "cypher")]
    fn labels_returns_vertex_label_list() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["Person", "Employee"], [("name", Value::Text("a".into()))])
            .expect("insert vertex");
        let plan = plan_gql("MATCH (n) WHERE n.name = 'a' RETURN labels(n) AS labels");

        let result = store
            .execute_plan_query(
                &plan,
                &params(),
                GqlExecutionContext {
                    resolved_labels: Some(
                        gleaph_graph_kernel::name_index::LabelIndex::try_from(ResolvedLabelTable {
                            vertex: vec![
                                ResolvedVertexLabel {
                                    name: "Person".to_string(),
                                    id: crate::test_labels::vertex_label_id_for_name("Person"),
                                },
                                ResolvedVertexLabel {
                                    name: "Employee".to_string(),
                                    id: crate::test_labels::vertex_label_id_for_name("Employee"),
                                },
                            ],
                            edge: Vec::new(),
                        })
                        .expect("labels"),
                    ),
                    ..Default::default()
                },
            )
            .expect("labels query");

        assert_eq!(result.rows.len(), 1);
        let Value::List(items) = result.rows[0].get("labels").expect("labels column") else {
            panic!("expected list");
        };
        let mut names: Vec<String> = items
            .iter()
            .map(|v| match v {
                Value::Text(t) => t.clone(),
                other => panic!("expected text label, got {other:?}"),
            })
            .collect();
        names.sort();
        assert_eq!(names, vec!["Employee".to_string(), "Person".to_string()]);
    }

    #[test]
    #[cfg(feature = "cypher")]
    fn label_returns_single_text_label() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["Person"], [("name", Value::Text("a".into()))])
            .expect("insert vertex");
        let plan = plan_gql("MATCH (n) WHERE n.name = 'a' RETURN label(n) AS label");

        let result = store
            .execute_plan_query(
                &plan,
                &params(),
                GqlExecutionContext {
                    resolved_labels: Some(
                        gleaph_graph_kernel::name_index::LabelIndex::try_from(ResolvedLabelTable {
                            vertex: vec![ResolvedVertexLabel {
                                name: "Person".to_string(),
                                id: crate::test_labels::vertex_label_id_for_name("Person"),
                            }],
                            edge: Vec::new(),
                        })
                        .expect("labels"),
                    ),
                    ..Default::default()
                },
            )
            .expect("label query");

        assert_eq!(result.rows.len(), 1);
        assert_eq!(
            result.rows[0].get("label"),
            Some(&Value::Text("Person".to_string()))
        );
    }

    #[test]
    #[cfg(feature = "cypher")]
    fn label_rejects_multi_label_vertex() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["Person", "Employee"], [("name", Value::Text("a".into()))])
            .expect("insert vertex");
        let plan = plan_gql("MATCH (n) WHERE n.name = 'a' RETURN label(n) AS label");
        let err = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect_err("label on multi-label vertex must fail");
        assert!(matches!(err, PlanQueryError::InvalidExpressionValue { .. }));
    }

    #[test]
    #[cfg(feature = "cypher")]
    fn labels_rejects_edge_argument() {
        let store = GraphStore::new();
        let a = store
            .insert_vertex_named(["Src"], Vec::<(&str, Value)>::new())
            .expect("src");
        let b = store
            .insert_vertex_named(["Dst"], Vec::<(&str, Value)>::new())
            .expect("dst");
        store
            .insert_directed_edge_named(a, b, Some("Knows"), Vec::<(&str, Value)>::new())
            .expect("edge");
        let plan = plan_gql("MATCH (a:Src)-[e]->(b:Dst) RETURN labels(e) AS labels");
        let err = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect_err("labels on edge must fail");
        assert!(matches!(err, PlanQueryError::InvalidExpressionValue { .. }));
    }

    #[test]
    fn type_returns_edge_label_name() {
        let store = GraphStore::new();
        let a = store
            .insert_vertex_named(["Src"], Vec::<(&str, Value)>::new())
            .expect("src");
        let b = store
            .insert_vertex_named(["Dst"], Vec::<(&str, Value)>::new())
            .expect("dst");
        store
            .insert_directed_edge_named(a, b, Some("Knows"), Vec::<(&str, Value)>::new())
            .expect("edge");
        let plan = plan_gql("MATCH (a:Src)-[e]->(b:Dst) RETURN type(e) AS typ");

        let result = store
            .execute_plan_query(
                &plan,
                &params(),
                GqlExecutionContext {
                    resolved_labels: Some(
                        gleaph_graph_kernel::name_index::LabelIndex::try_from(ResolvedLabelTable {
                            vertex: vec![
                                ResolvedVertexLabel {
                                    name: "Src".to_string(),
                                    id: crate::test_labels::vertex_label_id_for_name("Src"),
                                },
                                ResolvedVertexLabel {
                                    name: "Dst".to_string(),
                                    id: crate::test_labels::vertex_label_id_for_name("Dst"),
                                },
                            ],
                            edge: vec![ResolvedEdgeLabel::new(
                                "Knows",
                                crate::test_labels::edge_label_id_for_name("Knows"),
                                EdgeInlinePropertyProfile {
                                    byte_width: 0,
                                    encoding: EdgeInlinePropertyEncoding::RawBytes,
                                },
                            )],
                        })
                        .expect("labels"),
                    ),
                    ..Default::default()
                },
            )
            .expect("type query");

        assert_eq!(result.rows.len(), 1);
        assert_eq!(
            result.rows[0].get("typ"),
            Some(&Value::Text("Knows".to_string()))
        );
    }

    #[test]
    fn type_rejects_vertex_argument() {
        let store = GraphStore::new();
        store
            .insert_vertex_named(["Person"], Vec::<(&str, Value)>::new())
            .expect("vertex");
        let plan = plan_gql("MATCH (n:Person) RETURN type(n) AS typ");
        let err = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect_err("type on vertex must fail");
        assert!(matches!(err, PlanQueryError::InvalidExpressionValue { .. }));
    }
}
