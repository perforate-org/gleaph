//! A vertex `MERGE` over a graph of several shards (ADR 0170).
//!
//! A shard sees only its own store, so the Router first asks every shard which of the write's
//! read-prefix rows its `MERGE` pattern matches ([`probe`]), writing nothing. Each shard that
//! matched then runs `ON MATCH` for its matches, and the latest shard alone creates the rows no
//! other shard matched: [`skipping_creation_elsewhere`] keeps `ON CREATE` from the rows the
//! Router's [`MergeShareV1`] names, and [`mark`] names them on each row.

use std::collections::BTreeMap;

use gleaph_graph_kernel::plan_exec::MergeShareV1;
use leaph_gql::Value;
use leaph_gql::ast::{Expr, ExprKind};
use leaph_gql_planner::plan::PlanOp;

use crate::facade::GraphStore;
use crate::gql_execution_context::GqlExecutionContext;
use crate::plan::mutation::SeededMutationRow;
use crate::plan::query::{MutationRow, MutationRowReader, PlanQueryError};

/// The value each row carries into the write: whether another shard matched the row's pattern
/// and writes `ON MATCH` there. Only the Graph names it, so no query can.
const MERGED_ELSEWHERE: &str = "\u{0}gleaph_merged_elsewhere";

/// The pattern of the `MERGE` at the head of a write's `tail`.
pub(crate) fn matcher(tail: &[PlanOp]) -> Option<&[PlanOp]> {
    match tail.first() {
        Some(PlanOp::Merge { matcher, .. }) => Some(matcher),
        _ => None,
    }
}

/// The read-prefix rows of a write, one empty row when it has none.
pub(crate) fn rows_or_one(rows: Option<Vec<SeededMutationRow>>) -> Vec<SeededMutationRow> {
    rows.unwrap_or_else(|| vec![SeededMutationRow::default()])
}

/// Whether a `MERGE` pattern `matcher` matches each of `rows` in `store`, in order.
///
/// # Errors
///
/// Returns a [`PlanQueryError`] when a row cannot be read or the pattern fails.
pub(crate) async fn probe(
    store: &GraphStore,
    parameters: &BTreeMap<String, Value>,
    execution: &GqlExecutionContext,
    matcher: &[PlanOp],
    rows: &[SeededMutationRow],
) -> Result<Vec<bool>, PlanQueryError> {
    let mut matched = Vec::with_capacity(rows.len());
    for row in rows {
        let reader = MutationRowReader::new(
            store,
            parameters,
            execution,
            MutationRow {
                vertices: &row.vertices,
                edges: &row.edges,
                values: &row.values,
                carried: &row.carried,
            },
        )?;
        matched.push(!reader.matches(matcher, execution.clone()).await?.is_empty());
    }
    Ok(matched)
}

/// `tail` with its `MERGE` creating only the rows no other shard matched.
#[must_use]
pub(crate) fn skipping_creation_elsewhere(tail: &[PlanOp]) -> Vec<PlanOp> {
    let mut tail = tail.to_vec();
    if let Some(PlanOp::Merge { on_create, .. }) = tail.first_mut() {
        let elsewhere = Expr::new(ExprKind::Variable(MERGED_ELSEWHERE.to_owned()));
        on_create.insert(
            0,
            PlanOp::Filter {
                condition: Expr::new(ExprKind::Not(Box::new(elsewhere))),
            },
        );
    }
    tail
}

/// Name on each of `rows` whether another shard matched it, as `share` says.
pub(crate) fn mark(rows: &mut [SeededMutationRow], share: &MergeShareV1) {
    for (index, row) in (0_u32..).zip(rows) {
        row.values.insert(
            MERGED_ELSEWHERE.to_owned(),
            Value::Bool(share.merged_elsewhere(index)),
        );
    }
}
