//! `text_snippet(v.prop, q [, length])` and `text_highlights(v.prop, q)`: the matches of a TEXT
//! query in the values a query returns.
//!
//! Only the TEXT index's canister can analyze a value the way the index did (its dictionary lives
//! there), and it keeps no copy of the values. So the Router takes each call out of the plan before
//! dispatch, projecting the property itself under the call's alias ([`Marked::strip`]); once the
//! rows are final (filtered, ordered, windowed), it sends that column's values to the canister of
//! the TEXT index over `(label, property)` and puts the answers in their place ([`Marked::mark`]).
//! Only the returned rows are analyzed, each value up to `MAX_SNIPPET_SOURCE_BYTES`.
//!
//! `text_snippet` gives a record `{text, highlights}`: the window of the value (at most `length`
//! characters, 160 by default) that best matches `q`, with `…` where it cuts the value, and the
//! matches in it as `[start, end]` character offsets. `text_highlights` gives every match in the
//! value as such pairs. `q` reads as `text_score` reads it. A value that is not text gives null.

use std::collections::BTreeMap;

use gleaph_gql_ic_wire::{GqlWireRows, GqlWireValue, decode_rows_blob, encode_rows_blob};
use gleaph_graph_kernel::entry::GraphId;
use gleaph_graph_kernel::plan_exec::GqlQueryResult;
use gleaph_graph_kernel::text_wire::{
    CharSpan, MAX_SNIPPET_CALL_BYTES, MAX_SNIPPET_CHARS, TextSnippet, snippet_source,
};
use leaph_gql::ast::{Expr, ExprKind};
use leaph_gql_planner::expr_children::for_each_immediate_child_expr;
use leaph_gql_planner::plan::{PhysicalPlan, PlanOp, ProjectColumn};
use leaph_gql_planner::text_scan::proven_prefix_label;

use crate::RouterStore;
use crate::facade::stable::text_index_catalog;
use crate::state::RouterError;

/// The function that gives a snippet.
const TEXT_SNIPPET: &str = "text_snippet";
/// The function that gives every highlight.
const TEXT_HIGHLIGHTS: &str = "text_highlights";
/// A snippet's length when the call names none: two lines of a search result.
const DEFAULT_SNIPPET_CHARS: u32 = 160;

/// The two functions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Function {
    Snippet,
    Highlights,
}

impl Function {
    const ALL: [Self; 2] = [Self::Snippet, Self::Highlights];

    const fn name(self) -> &'static str {
        match self {
            Self::Snippet => TEXT_SNIPPET,
            Self::Highlights => TEXT_HIGHLIGHTS,
        }
    }
}

/// What a call asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    /// The best window of at most this many characters.
    Snippet { chars: u32 },
    /// Every match.
    Highlights,
}

/// One projected call, taken out of the plan.
#[derive(Clone, Debug, PartialEq)]
struct MarkedColumn {
    /// The column the call's value goes to.
    alias: String,
    variable: String,
    property: String,
    /// The query: a TEXT literal or a parameter.
    query: Expr,
    shape: Shape,
}

/// The calls a plan projected, to answer once its rows are final.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Marked {
    columns: Vec<MarkedColumn>,
}

impl Marked {
    /// Takes every `text_snippet` and `text_highlights` call out of `plan`'s projections, each
    /// replaced by the property it reads. Fails closed on a call inside another projected
    /// expression or without an alias, and on a writing plan; a call anywhere else (a filter, a
    /// sub-plan) stays for the Graph to refuse.
    pub(crate) fn strip(plan: &PhysicalPlan) -> Result<(PhysicalPlan, Self), RouterError> {
        let mut columns = Vec::new();
        let mut ops = Vec::with_capacity(plan.ops().len());
        // Only the last projection gives the rows the caller sees.
        let last_project = plan
            .ops()
            .iter()
            .rposition(|op| matches!(op, PlanOp::Project { .. }));
        for (at, op) in plan.ops().iter().enumerate() {
            match op {
                PlanOp::Project {
                    columns: projected, ..
                } if Some(at) != last_project => {
                    if projected
                        .iter()
                        .any(|column| mentions_marking(&column.expr))
                    {
                        return Err(RouterError::InvalidArgument(format!(
                            "{TEXT_SNIPPET} and {TEXT_HIGHLIGHTS} are only supported in the final RETURN"
                        )));
                    }
                    ops.push(op.clone());
                }
                PlanOp::Project {
                    columns: projected,
                    distinct,
                } => {
                    let mut rewritten = Vec::with_capacity(projected.len());
                    for column in projected {
                        rewritten.push(match marked_call(column)? {
                            Some((marked, read)) => {
                                columns.push(marked);
                                read
                            }
                            None => column.clone(),
                        });
                    }
                    ops.push(PlanOp::Project {
                        columns: rewritten,
                        distinct: *distinct,
                    });
                }
                // A call anywhere else reaches the Graph, which knows no such function.
                other => ops.push(other.clone()),
            }
        }
        let marked = Self { columns };
        if !marked.is_empty() && plan.has_dml() {
            return Err(RouterError::InvalidArgument(format!(
                "{TEXT_SNIPPET} and {TEXT_HIGHLIGHTS} are only supported in reading queries"
            )));
        }
        Ok((
            PhysicalPlan::from_parts(ops, plan.diagnostics().clone(), plan.annotations().clone()),
            marked,
        ))
    }

    /// Whether the plan projected no call.
    pub(crate) fn is_empty(&self) -> bool {
        self.columns.is_empty()
    }

    /// Puts each call's answer in its column of `result`'s rows: asks the canister of the TEXT
    /// index over the call's `(label, property)` of `graph_id`, `plan` (the dispatched one)
    /// naming the variable's label.
    pub(crate) async fn mark(
        &self,
        target: MarkTarget<'_>,
        result: &mut GqlQueryResult,
    ) -> Result<(), RouterError> {
        if self.is_empty() {
            return Ok(());
        }
        let Some(blob) = result.rows_blob.take() else {
            return Ok(());
        };
        let mut rows = decode_rows_blob(&blob)
            .map_err(|e| RouterError::InvalidArgument(format!("failed to decode rows: {e}")))?;
        let params =
            gleaph_gql_ic::wire::decode_gql_params_blob(target.params_blob).map_err(|e| {
                RouterError::InvalidArgument(format!("failed to decode GQL parameters: {e}"))
            })?;
        for column in &self.columns {
            let query = resolve_query(&column.query, &params)?;
            let canister = column.canister(&target)?;
            let values = column_values(&rows, &column.alias);
            let answers = ask(canister, &query, column.shape, &values).await?;
            put_answers(&mut rows, &column.alias, answers);
        }
        result.rows_blob =
            Some(encode_rows_blob(&rows).map_err(|e| {
                RouterError::InvalidArgument(format!("failed to encode rows: {e}"))
            })?);
        Ok(())
    }
}

/// Where [`Marked::mark`] resolves its TEXT indexes and query parameters.
pub(crate) struct MarkTarget<'a> {
    pub(crate) graph_id: GraphId,
    pub(crate) plan: &'a PhysicalPlan,
    pub(crate) params_blob: &'a [u8],
    pub(crate) store: &'a RouterStore,
}

impl MarkedColumn {
    /// The canister of the one ready TEXT index over the variable's label and the property.
    fn canister(&self, target: &MarkTarget<'_>) -> Result<candid::Principal, RouterError> {
        let property_id = target
            .store
            .lookup_property_id(target.graph_id, &self.property)
            .map_err(|e| RouterError::NotFound(format!("property {}: {e}", self.property)))?;
        let label_id = match variable_label(target.plan, &self.variable) {
            Some(label) => Some(
                target
                    .store
                    .lookup_vertex_label_id(target.graph_id, &label)
                    .map_err(|e| RouterError::InvalidArgument(format!("label {label}: {e}")))?,
            ),
            None => None,
        };
        let mut covering: Vec<_> =
            text_index_catalog::planning_visible_text_indexes(target.graph_id)
                .into_iter()
                .filter(|def| {
                    def.property_id == property_id && label_id.is_none_or(|id| def.label_id == id)
                })
                .collect();
        covering.sort_by_key(|def| def.text_index_id);
        let labels: std::collections::BTreeSet<_> =
            covering.iter().map(|def| def.label_id).collect();
        if labels.len() > 1 {
            return Err(RouterError::InvalidArgument(format!(
                "several TEXT indexes cover `{}`; give `{}` a label in the pattern",
                self.property, self.variable
            )));
        }
        covering
            .into_iter()
            .next()
            .and_then(|def| def.target)
            .ok_or_else(|| {
                RouterError::NotFound(format!(
                    "no ready TEXT index covers `{}.{}` for {}",
                    self.variable,
                    self.property,
                    self.function()
                ))
            })
    }

    const fn function(&self) -> &'static str {
        match self.shape {
            Shape::Snippet { .. } => Function::Snippet.name(),
            Shape::Highlights => Function::Highlights.name(),
        }
    }
}

/// The call `column` projects, if it is one, and the column that reads its property instead.
fn marked_call(
    column: &ProjectColumn,
) -> Result<Option<(MarkedColumn, ProjectColumn)>, RouterError> {
    let ExprKind::FunctionCall { args, distinct, .. } = &column.expr.kind else {
        if mentions_marking(&column.expr) {
            return Err(RouterError::InvalidArgument(format!(
                "{TEXT_SNIPPET} and {TEXT_HIGHLIGHTS} must be the whole projected expression"
            )));
        }
        return Ok(None);
    };
    let Some(function) = marking_function(&column.expr) else {
        if args.iter().any(mentions_marking) {
            return Err(RouterError::InvalidArgument(format!(
                "{TEXT_SNIPPET} and {TEXT_HIGHLIGHTS} must be the whole projected expression"
            )));
        }
        return Ok(None);
    };
    let invalid = |why: &str| RouterError::InvalidArgument(format!("{}: {why}", function.name()));
    if *distinct {
        return Err(invalid("DISTINCT is not accepted"));
    }
    let (read, query, length) = match (function, args.as_slice()) {
        (_, [read, query]) => (read, query, None),
        (Function::Snippet, [read, query, length]) => (read, query, Some(length)),
        (Function::Snippet, _) => return Err(invalid("expects (v.property, query [, length])")),
        (Function::Highlights, _) => return Err(invalid("expects (v.property, query)")),
    };
    let ExprKind::PropertyAccess {
        expr: target,
        property,
    } = &read.kind
    else {
        return Err(invalid(
            "the first argument must be `<variable>.<property>`",
        ));
    };
    let ExprKind::Variable(variable) = &target.kind else {
        return Err(invalid(
            "the first argument must be a property of a variable",
        ));
    };
    if !matches!(query.kind, ExprKind::Literal(_) | ExprKind::Parameter(_)) {
        return Err(invalid("the query must be a string literal or parameter"));
    }
    let shape = match (function, length) {
        (Function::Highlights, _) => Shape::Highlights,
        (Function::Snippet, None) => Shape::Snippet {
            chars: DEFAULT_SNIPPET_CHARS,
        },
        (Function::Snippet, Some(length)) => Shape::Snippet {
            chars: snippet_length(length)
                .ok_or_else(|| invalid("the length must be a positive integer literal"))?,
        },
    };
    let alias = column
        .alias
        .as_ref()
        .ok_or_else(|| invalid("the column needs an alias (`... AS snippet`)"))?;
    Ok(Some((
        MarkedColumn {
            alias: alias.to_string(),
            variable: variable.clone(),
            property: property.clone(),
            query: query.clone(),
            shape,
        },
        ProjectColumn {
            expr: read.clone(),
            alias: column.alias.clone(),
        },
    )))
}

/// A literal positive length, clamped to [`MAX_SNIPPET_CHARS`].
fn snippet_length(length: &Expr) -> Option<u32> {
    let ExprKind::Literal(value) = &length.kind else {
        return None;
    };
    let chars = match value {
        leaph_gql::Value::Int8(n) => i64::from(*n),
        leaph_gql::Value::Int16(n) => i64::from(*n),
        leaph_gql::Value::Int32(n) => i64::from(*n),
        leaph_gql::Value::Int64(n) => *n,
        leaph_gql::Value::Uint8(n) => i64::from(*n),
        leaph_gql::Value::Uint16(n) => i64::from(*n),
        leaph_gql::Value::Uint32(n) => i64::from(*n),
        leaph_gql::Value::Uint64(n) => i64::try_from(*n).unwrap_or(i64::MAX),
        _ => return None,
    };
    (chars > 0).then(|| {
        u32::try_from(chars)
            .unwrap_or(u32::MAX)
            .min(MAX_SNIPPET_CHARS)
    })
}

/// The function `expr` calls, when it calls one of the two.
fn marking_function(expr: &Expr) -> Option<Function> {
    let ExprKind::FunctionCall { name, .. } = &expr.kind else {
        return None;
    };
    let [function] = name.parts.as_slice() else {
        return None;
    };
    Function::ALL
        .into_iter()
        .find(|known| function.eq_ignore_ascii_case(known.name()))
}

/// Whether `expr` calls either function anywhere in it.
fn mentions_marking(expr: &Expr) -> bool {
    if marking_function(expr).is_some() {
        return true;
    }
    let mut found = false;
    for_each_immediate_child_expr(expr, |child| found = found || mentions_marking(child));
    found
}

/// The label the plan proves for `variable`: a labeled scan, or an `IS LABELED` guard (a TEXT
/// scan's label lowers to the latter).
fn variable_label(plan: &PhysicalPlan, variable: &str) -> Option<String> {
    plan.ops()
        .iter()
        .find_map(|op| match op {
            PlanOp::TextScan {
                variable: scanned,
                label,
                ..
            } if scanned.as_ref() == variable => Some(label.as_ref().to_string()),
            _ => None,
        })
        .or_else(|| proven_prefix_label(plan.ops(), variable))
}

/// The query text: a TEXT literal, or a parameter holding one.
fn resolve_query(
    query: &Expr,
    params: &BTreeMap<String, leaph_gql::Value>,
) -> Result<String, RouterError> {
    let value = match &query.kind {
        ExprKind::Literal(value) => Some(value),
        ExprKind::Parameter(name) => params.get(name.strip_prefix('$').unwrap_or(name)),
        _ => None,
    };
    match value {
        Some(leaph_gql::Value::Text(text)) => Ok(text.clone()),
        Some(_) => Err(RouterError::InvalidArgument(
            "the query of text_snippet / text_highlights must be a string".into(),
        )),
        None => Err(RouterError::InvalidArgument(
            "missing parameter for the query of text_snippet / text_highlights".into(),
        )),
    }
}

/// Each row's value of column `alias`: its text, as much as the canister reads, or `None`.
fn column_values(rows: &GqlWireRows, alias: &str) -> Vec<Option<String>> {
    rows.rows
        .iter()
        .map(|row| {
            row.columns
                .iter()
                .find(|(name, _)| name == alias)
                .and_then(|(_, value)| match value {
                    GqlWireValue::Text(text) => Some(snippet_source(text).to_owned()),
                    _ => None,
                })
        })
        .collect()
}

/// Replaces each row's value of column `alias` with its answer.
fn put_answers(rows: &mut GqlWireRows, alias: &str, answers: Vec<GqlWireValue>) {
    for (row, answer) in rows.rows.iter_mut().zip(answers) {
        if let Some((_, value)) = row.columns.iter_mut().find(|(name, _)| name == alias) {
            *value = answer;
        }
    }
}

/// `[start, end]`.
fn span_value(span: CharSpan) -> GqlWireValue {
    GqlWireValue::List(vec![
        GqlWireValue::Int64(i64::from(span.start)),
        GqlWireValue::Int64(i64::from(span.end)),
    ])
}

fn spans_value(spans: Vec<CharSpan>) -> GqlWireValue {
    GqlWireValue::List(spans.into_iter().map(span_value).collect())
}

fn snippet_value(snippet: TextSnippet) -> GqlWireValue {
    GqlWireValue::Record(vec![
        ("text".to_owned(), GqlWireValue::Text(snippet.text)),
        ("highlights".to_owned(), spans_value(snippet.highlights)),
    ])
}

/// The answers for `values`, in order (null for a value that is not text), in calls of at most
/// [`MAX_SNIPPET_CALL_BYTES`].
async fn ask(
    canister: candid::Principal,
    query: &str,
    shape: Shape,
    values: &[Option<String>],
) -> Result<Vec<GqlWireValue>, RouterError> {
    let texts: Vec<&String> = values.iter().flatten().collect();
    let mut answers: Vec<GqlWireValue> = Vec::with_capacity(texts.len());
    for batch in batches(&texts) {
        let batch: Vec<String> = batch.iter().map(|text| (*text).clone()).collect();
        match shape {
            Shape::Snippet { chars } => answers.extend(
                call_snippets(canister, query, batch, chars)
                    .await?
                    .into_iter()
                    .map(snippet_value),
            ),
            Shape::Highlights => answers.extend(
                call_highlights(canister, query, batch)
                    .await?
                    .into_iter()
                    .map(spans_value),
            ),
        }
    }
    if answers.len() != texts.len() {
        return Err(RouterError::Internal(format!(
            "the text canister answered {} of {} values",
            answers.len(),
            texts.len()
        )));
    }
    let mut answers = answers.into_iter();
    Ok(values
        .iter()
        .map(|value| match value {
            Some(_) => answers.next().unwrap_or(GqlWireValue::Null),
            None => GqlWireValue::Null,
        })
        .collect())
}

/// `texts` cut into runs of at most [`MAX_SNIPPET_CALL_BYTES`] (a text alone is never more).
fn batches<'t>(texts: &'t [&'t String]) -> Vec<&'t [&'t String]> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut bytes = 0_usize;
    for (at, text) in texts.iter().enumerate() {
        if at > start && bytes.saturating_add(text.len()) > MAX_SNIPPET_CALL_BYTES {
            out.push(&texts[start..at]);
            start = at;
            bytes = 0;
        }
        bytes = bytes.saturating_add(text.len());
    }
    if start < texts.len() {
        out.push(&texts[start..]);
    }
    out
}

#[cfg(target_family = "wasm")]
async fn call_snippets(
    canister: candid::Principal,
    query: &str,
    texts: Vec<String>,
    chars: u32,
) -> Result<Vec<TextSnippet>, RouterError> {
    use ic_cdk::call::Call;
    Call::bounded_wait(canister, "snippets")
        .with_args(&(query, texts, chars))
        .await
        .map_err(|e| RouterError::Internal(format!("text snippets call failed: {e}")))?
        .candid::<Result<Vec<TextSnippet>, String>>()
        .map_err(|_| RouterError::Internal("text snippets decode failed".into()))?
        .map_err(|detail| RouterError::InvalidArgument(format!("text snippets rejected: {detail}")))
}

#[cfg(target_family = "wasm")]
async fn call_highlights(
    canister: candid::Principal,
    query: &str,
    texts: Vec<String>,
) -> Result<Vec<Vec<CharSpan>>, RouterError> {
    use ic_cdk::call::Call;
    Call::bounded_wait(canister, "highlights")
        .with_args(&(query, texts))
        .await
        .map_err(|e| RouterError::Internal(format!("text highlights call failed: {e}")))?
        .candid::<Result<Vec<Vec<CharSpan>>, String>>()
        .map_err(|_| RouterError::Internal("text highlights decode failed".into()))?
        .map_err(|detail| {
            RouterError::InvalidArgument(format!("text highlights rejected: {detail}"))
        })
}

#[cfg(not(target_family = "wasm"))]
async fn call_snippets(
    _canister: candid::Principal,
    _query: &str,
    _texts: Vec<String>,
    _chars: u32,
) -> Result<Vec<TextSnippet>, RouterError> {
    Err(RouterError::Internal(
        "text snippets need the canister runtime".into(),
    ))
}

#[cfg(not(target_family = "wasm"))]
async fn call_highlights(
    _canister: candid::Principal,
    _query: &str,
    _texts: Vec<String>,
) -> Result<Vec<Vec<CharSpan>>, RouterError> {
    Err(RouterError::Internal(
        "text highlights need the canister runtime".into(),
    ))
}

#[cfg(test)]
mod tests;
