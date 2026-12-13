//! `OPTIONAL MATCH` whose pattern crosses shards (ADR 0167).
//!
//! Each row walks the pattern on its own, its expands handing it to other shards as a plan's do.
//! A row whose pattern matched nowhere it could reach here is padded with nulls here; one whose
//! pattern went on elsewhere leaves its padded row with the Router, and each shard that completes
//! the pattern for it tells the Router so. Once nothing runs, the Router sends back the padded
//! rows no shard matched, to go on after the optional match where they began.

use gleaph_graph_kernel::federation::ShardId;
use gleaph_graph_kernel::walk_wire::WalkResumeV1;
use leaph_gql_planner::plan::PlanOp;

use super::super::super::error::PlanQueryError;
use super::super::super::row::PlanRow;
use super::super::context::ExecuteCtx;
use super::super::expand::Trail;
use super::super::ops::subplan_written_vars;
use super::shortest::origin_key;
use super::{Optional, Scope, WalkExit, carry_out, walk_in};
use crate::plan::seed_anchor::{WalkEntry, WalkFrom};

/// Run the optional match at op `at` (`sub_plan` its pattern) over `rows`: the rows it matched
/// or padded here, and in `exits` the rows it handed on and the paddings it left with the Router.
pub(super) async fn begin(
    ctx: &ExecuteCtx<'_>,
    (own, at): (ShardId, u32),
    sub_plan: &[PlanOp],
    rows: Vec<PlanRow>,
    exits: &mut Vec<WalkExit>,
) -> Result<Vec<PlanRow>, PlanQueryError> {
    let written = subplan_written_vars(sub_plan);
    let mut out = Vec::new();
    for row in rows {
        let origin = origin(ctx, own, &row)?;
        let from = WalkFrom {
            base: 0,
            entry: WalkEntry::Start,
        };
        let walked = Box::pin(walk_in(
            ctx,
            sub_plan,
            from,
            vec![row.clone()],
            Scope::Optional,
        ))
        .await?;
        let crossed = !walked.exits.is_empty();
        exits.extend(
            walked
                .exits
                .into_iter()
                .map(|exit| within(exit, at, &origin)),
        );
        if !walked.rows.is_empty() {
            out.extend(walked.rows);
            continue;
        }
        let mut padded = row;
        padded.pad_unbound_with_null(&written);
        if crossed {
            let mut padding = carry_out(ctx, own, WalkResumeV1::Padding(at), &padded, None)?;
            padding.optional = Optional::Origin(origin);
            exits.push(padding);
        } else {
            out.push(padded);
        }
    }
    Ok(out)
}

/// Walk on, inside the pattern of the optional match `op` (op `at` of the plan), the rows
/// another shard handed here at `resume` in the pattern: the rows that complete it here, each
/// told to the Router as a match for the row its walk began from (`origins`, one per row).
pub(super) async fn resume(
    ctx: &ExecuteCtx<'_>,
    (own, at): (ShardId, u32),
    op: &PlanOp,
    (resume, origins, trails): (WalkResumeV1, Vec<Vec<u8>>, Vec<Trail>),
    rows: Vec<PlanRow>,
    exits: &mut Vec<WalkExit>,
) -> Result<Vec<PlanRow>, PlanQueryError> {
    let PlanOp::OptionalMatch { sub_plan } = op else {
        return Err(PlanQueryError::UnsupportedOp(
            "walk resumes inside an op that is no optional match",
        ));
    };
    let inner = usize::try_from(resume.op()).unwrap_or(usize::MAX);
    let rest = sub_plan
        .get(inner..)
        .filter(|rest| !rest.is_empty())
        .ok_or(PlanQueryError::UnsupportedOp(
            "walk resumes past an optional match's pattern",
        ))?;
    if origins.len() != rows.len() {
        return Err(PlanQueryError::UnsupportedOp(
            "walk resumes an optional match's rows without their origins",
        ));
    }
    let mut trails = trails.into_iter();
    let mut out = Vec::new();
    for (row, origin) in rows.into_iter().zip(origins) {
        let entry = match resume {
            WalkResumeV1::Before(_) => WalkEntry::Start,
            WalkResumeV1::FinishingHop(_) => WalkEntry::FinishingHop,
            WalkResumeV1::Extending(_) => WalkEntry::Extending(vec![trails.next().ok_or(
                PlanQueryError::UnsupportedOp("walk extends a path without its trail"),
            )?]),
            _ => {
                return Err(PlanQueryError::UnsupportedOp(
                    "an optional match's pattern crosses shards only at its expands",
                ));
            }
        };
        let from = WalkFrom { base: inner, entry };
        let walked = Box::pin(walk_in(ctx, rest, from, vec![row], Scope::Optional)).await?;
        exits.extend(
            walked
                .exits
                .into_iter()
                .map(|exit| within(exit, at, &origin)),
        );
        if !walked.rows.is_empty() {
            exits.push(WalkExit {
                shard: own,
                resume: WalkResumeV1::Matched(at),
                row: PlanRow::new(),
                trail: None,
                candidate: None,
                optional: Optional::Origin(origin),
            });
            out.extend(walked.rows);
        }
    }
    Ok(out)
}

/// What names the row an optional match began from, across every shard: this shard and the row.
fn origin(ctx: &ExecuteCtx<'_>, own: ShardId, row: &PlanRow) -> Result<Vec<u8>, PlanQueryError> {
    let mut key = own.to_le_bytes().to_vec();
    key.extend(origin_key(ctx, row)?);
    Ok(key)
}

fn within(mut exit: WalkExit, at: u32, origin: &[u8]) -> WalkExit {
    exit.optional = Optional::Within(at, origin.to_vec());
    exit
}
