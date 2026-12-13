//! The single owner of "which leading anchor can a Router seed row replace".
//!
//! Router seeds are bounded index/label lookups. An unlabeled full `NodeScan` and a
//! `ConditionalIndexScan` (which may fall back to a full scan) do not pin a bounded anchor and
//! must never be skipped from the plan; the Graph executor then executes them normally.

use std::borrow::Cow;

use leaph_gql_planner::PlanOp;

use super::query::PlanRow;

/// True for a leading anchor op whose result a Router seed row can represent.
pub(crate) fn is_seed_skippable_anchor(op: &PlanOp) -> bool {
    matches!(
        op,
        PlanOp::NodeScan { label: Some(_), .. }
            | PlanOp::IndexScan { .. }
            | PlanOp::IndexIntersection { .. }
            | PlanOp::IndexUnion { .. }
            | PlanOp::EdgeIndexScan { .. }
    )
}

/// The variable a seed-skippable anchor binds, when it binds exactly one.
pub(crate) fn seeded_anchor_variable(op: &PlanOp) -> Option<&str> {
    match op {
        PlanOp::NodeScan { variable, .. }
        | PlanOp::IndexScan { variable, .. }
        | PlanOp::IndexIntersection { variable, .. }
        | PlanOp::IndexUnion { variable, .. }
        | PlanOp::EdgeIndexScan { variable, .. } => Some(variable.as_ref()),
        _ => None,
    }
}

/// A read plan's ops paired with the rows they start from.
///
/// The only way to run a read plan from supplied rows. Ordinary rows run every op; Router seed rows
/// stand for the leading anchors whose variable every row binds, so those anchors are
/// removed once here - at the head of the plan and, recursively, at the head of each arm of a
/// leading `CartesianProduct` (disconnected `MATCH` patterns, nested left-deep for three or more).
/// The removed anchors are kept so the caller revalidates exactly what was removed.
///
/// Removal is an optimization, not a correctness rule: an anchor left in place runs over rows that
/// already bind its variable, and [`PlanRow::bind`] keeps only the rows whose binding it confirms.
pub struct SeededPlan<'a> {
    ops: Cow<'a, [PlanOp]>,
    replaced: Vec<&'a PlanOp>,
    rows: Vec<PlanRow>,
    walk: Option<WalkFrom>,
}

/// Where a read that may cross to another shard (ADR 0162) starts in its plan.
#[derive(Clone, Debug)]
pub(crate) struct WalkFrom {
    /// Index in the whole plan of the first op the run starts from.
    pub(crate) base: usize,
    pub(crate) entry: WalkEntry,
}

/// How a walk enters its first op.
#[derive(Clone, Debug)]
pub(crate) enum WalkEntry {
    /// Run the first op as written.
    Start,
    /// Run the plan from its first op on the one empty row every shard starts from: rows that
    /// read no graph come out the same on every shard.
    StartAlike,
    /// The first op is an expand another shard ran into this shard's vertex: finish that hop.
    FinishingHop,
    /// The first op is a variable-length expand whose paths other shards walked here: walk on
    /// from where each row's trail arrived (ADR 0163), one trail per row.
    Extending(Vec<super::query::Trail>),
    /// The first op is a shortest path whose searches other shards ran here: search on from
    /// where each row's trail arrived (ADR 0164), one trail per row.
    Searching {
        trails: Vec<super::query::Trail>,
        /// The ops that find the search's destinations, from the part of the plan before it,
        /// for rows that do not bind the destination.
        destination: Option<super::query::Destination>,
    },
    /// The first op is a `SHORTEST k GROUP` search whose kept paths the Router sent here: gather
    /// each run of rows of these sizes into one row (ADR 0165).
    Gathering(Vec<usize>),
    /// The first op is a join (or holds it this many levels down its left arms) whose left arm
    /// another shard ran: run its right arm over the rows, then the joins around it (ADR 0166).
    Joining { depth: u32 },
    /// The first op is an optional match inside whose pattern other shards' walks handed rows
    /// here at `resume`: walk on inside it, row by row, each from its origin (ADR 0167).
    Within {
        resume: gleaph_graph_kernel::walk_wire::WalkResumeV1,
        origins: Vec<Vec<u8>>,
        trails: Vec<super::query::Trail>,
    },
}

impl<'a> SeededPlan<'a> {
    /// Rows that every op runs over (a fresh empty row, correlated outer rows).
    pub fn plain(ops: &'a [PlanOp], rows: Vec<PlanRow>) -> Self {
        Self {
            ops: Cow::Borrowed(ops),
            replaced: Vec::new(),
            rows,
            walk: None,
        }
    }

    /// Rows another shard's walk handed over, picked up at `resume` in the whole plan `ops`.
    ///
    /// # Errors
    ///
    /// Returns [`PlanQueryError::InvalidExpressionValue`] when `resume` lies past the plan, or at
    /// its end other than before it.
    pub(crate) fn resumed(
        ops: &'a [PlanOp],
        resume: gleaph_graph_kernel::walk_wire::WalkResumeV1,
        rows: Vec<PlanRow>,
        carry: super::query::WalkCarry,
    ) -> Result<Self, super::query::PlanQueryError> {
        use gleaph_graph_kernel::walk_wire::WalkResumeV1;
        let within = match &carry {
            super::query::WalkCarry::Within { at, .. } => Some(*at),
            _ => None,
        };
        let base = usize::try_from(within.unwrap_or_else(|| resume.op())).unwrap_or(usize::MAX);
        // Rows may resume before the plan's end only when they have no op left to run: a write's
        // walked read that ends with an optional pattern pads its unmatched rows there
        // (ADR 0172).
        let finished = within.is_none() && matches!(resume, WalkResumeV1::Before(_));
        let rest = ops
            .get(base..)
            .filter(|rest| !rest.is_empty() || finished)
            .ok_or_else(|| super::query::PlanQueryError::InvalidExpressionValue {
                expression: format!("walk resumes at op {base} of a {}-op plan", ops.len()),
            })?;
        let (trails, groups) = match carry {
            super::query::WalkCarry::Trails(trails) => (trails, Vec::new()),
            super::query::WalkCarry::Groups(groups) => (Vec::new(), groups),
            super::query::WalkCarry::Within {
                origins, trails, ..
            } => {
                return Ok(Self {
                    ops: Cow::Borrowed(rest),
                    replaced: Vec::new(),
                    rows,
                    walk: Some(WalkFrom {
                        base,
                        entry: WalkEntry::Within {
                            resume,
                            origins,
                            trails,
                        },
                    }),
                });
            }
        };
        let entry = match resume {
            WalkResumeV1::Before(_) => WalkEntry::Start,
            WalkResumeV1::Grouping(_) => WalkEntry::Gathering(groups),
            WalkResumeV1::Joining(join) => WalkEntry::Joining { depth: join.depth },
            WalkResumeV1::Spread(_) => {
                return Err(super::query::PlanQueryError::InvalidExpressionValue {
                    expression: "rows spread to every shard resume only as joining rows".into(),
                });
            }
            WalkResumeV1::FinishingHop(_) => WalkEntry::FinishingHop,
            WalkResumeV1::Extending(_) => WalkEntry::Extending(trails),
            WalkResumeV1::Searching(_) => WalkEntry::Searching {
                trails,
                destination: match rest.first() {
                    Some(PlanOp::ShortestPath { dst, .. }) => {
                        match super::query::destination_scan(&ops[..base], dst) {
                            super::query::DestinationScan::Found(_, destination) => {
                                Some(destination)
                            }
                            super::query::DestinationScan::Absent
                            | super::query::DestinationScan::Unsupported => None,
                        }
                    }
                    _ => None,
                },
            },
            WalkResumeV1::Candidate(_)
            | WalkResumeV1::Padding(_)
            | WalkResumeV1::Matched(_)
            | WalkResumeV1::Writing(_) => {
                return Err(super::query::PlanQueryError::InvalidExpressionValue {
                    expression: "candidates, paddings and matches are the Router's to settle, and rows to write come as seeds; none is a point to resume at".into(),
                });
            }
        };
        Ok(Self {
            ops: Cow::Borrowed(rest),
            replaced: Vec::new(),
            rows,
            walk: Some(WalkFrom { base, entry }),
        })
    }

    /// Let the read hand rows to other shards when its walk reaches their vertices (ADR 0162).
    /// `plan` is the whole plan the ops came from; a run whose ops are not a suffix of it (a
    /// seeded `CartesianProduct` arm) stays on this shard.
    #[must_use]
    pub(crate) fn walking(mut self, plan: &[PlanOp]) -> Self {
        let Some(base) = plan.len().checked_sub(self.ops.len()) else {
            return self;
        };
        let suffix = match &self.ops {
            Cow::Borrowed(ops) => plan
                .get(base..)
                .is_some_and(|rest| std::ptr::eq(rest, *ops)),
            // Seed rows replaced anchors in the arms of the plan's leading `CartesianProduct`:
            // the ops are still the plan's from `base`, op for op (ADR 0166).
            Cow::Owned(_) => matches!(plan.get(base), Some(PlanOp::CartesianProduct { .. })),
        };
        let alike = base == 0
            && self.replaced.is_empty()
            && matches!(self.ops, Cow::Borrowed(_))
            && matches!(self.rows.as_slice(), [row] if row.iter().next().is_none());
        if self.walk.is_none() && suffix {
            self.walk = Some(WalkFrom {
                base,
                entry: if alike {
                    WalkEntry::StartAlike
                } else {
                    WalkEntry::Start
                },
            });
        }
        self
    }

    /// Where the run starts in its plan when it may cross shards; `None` when it stays here.
    pub(crate) fn take_walk(&mut self) -> Option<WalkFrom> {
        self.walk.take()
    }

    /// Router seed rows: the leading seedable anchors they bind are replaced by the rows.
    ///
    /// An explicitly empty seed relation binds every variable vacuously, so every leading anchor
    /// is replaced and the plan yields what the residual ops make of zero rows.
    pub fn router_seed(ops: &'a [PlanOp], rows: Vec<PlanRow>) -> Self {
        let mut replaced = Vec::new();
        let ops = without_seeded_anchors(ops, &rows, &mut replaced);
        Self {
            ops,
            replaced,
            rows,
            walk: None,
        }
    }

    /// The variable the seed rows bind in place of the plan's first anchor; `None` when no seed
    /// rows replaced one.
    pub fn seeded_variable(&self) -> Option<&'a str> {
        self.replaced
            .first()
            .and_then(|op| seeded_anchor_variable(op))
    }

    /// The anchors the seed rows replaced, in plan order.
    pub fn replaced_anchors(&self) -> &[&'a PlanOp] {
        &self.replaced
    }

    pub fn ops(&self) -> &[PlanOp] {
        &self.ops
    }

    /// The ops to run and the rows to start them from.
    pub fn into_parts(self) -> (Cow<'a, [PlanOp]>, Vec<PlanRow>) {
        (self.ops, self.rows)
    }
}

fn without_seeded_anchors<'a>(
    ops: &'a [PlanOp],
    rows: &[PlanRow],
    replaced: &mut Vec<&'a PlanOp>,
) -> Cow<'a, [PlanOp]> {
    let seeded = |op: &PlanOp| {
        is_seed_skippable_anchor(op)
            && seeded_anchor_variable(op)
                .is_some_and(|name| rows.iter().all(|row| row.contains_key(name)))
    };
    let skip = ops.iter().take_while(|op| seeded(op)).count();
    replaced.extend(&ops[..skip]);
    let rest = &ops[skip..];
    let Some((PlanOp::CartesianProduct { left, right }, tail)) = rest.split_first() else {
        return Cow::Borrowed(rest);
    };
    let left_ops = without_seeded_anchors(left, rows, replaced);
    let right_ops = without_seeded_anchors(right, rows, replaced);
    // A borrowed result of full length is the arm itself; anything else replaced an anchor.
    let unchanged = |arm: &Cow<'_, [PlanOp]>, original: &[PlanOp]| matches!(arm, Cow::Borrowed(ops) if ops.len() == original.len());
    if unchanged(&left_ops, left) && unchanged(&right_ops, right) {
        return Cow::Borrowed(rest);
    }
    let mut owned = Vec::with_capacity(rest.len());
    owned.push(PlanOp::CartesianProduct {
        left: left_ops.into_owned(),
        right: right_ops.into_owned(),
    });
    owned.extend_from_slice(tail);
    Cow::Owned(owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use leaph_gql::Value;
    use leaph_gql::ast::CmpOp;
    use leaph_gql_planner::plan::{NodeLabelRef, ScanValue};

    fn node_scan(label: Option<&str>) -> PlanOp {
        PlanOp::NodeScan {
            variable: "n".into(),
            label: label.map(NodeLabelRef::from),
            property_projection: None,
        }
    }

    fn index_scan() -> PlanOp {
        PlanOp::IndexScan {
            variable: "n".into(),
            property: "name".into(),
            value: ScanValue::Literal(Value::Int64(1)),
            cmp: CmpOp::Eq,
            property_projection: None,
            ordered_by_sort: None,
        }
    }

    #[test]
    fn only_bounded_anchors_are_seed_skippable() {
        assert!(is_seed_skippable_anchor(&node_scan(Some("Person"))));
        assert!(!is_seed_skippable_anchor(&node_scan(None)));
        assert!(is_seed_skippable_anchor(&index_scan()));

        let conditional = PlanOp::ConditionalIndexScan {
            candidates: Vec::new(),
            fallback_label: None,
            fallback_variable: "n".into(),
            property_projection: None,
        };
        assert!(
            !is_seed_skippable_anchor(&conditional),
            "a conditional scan may fall back to a full scan and cannot be replaced by a seed"
        );
    }

    #[test]
    fn seeded_anchor_variable_names_the_bound_variable() {
        assert_eq!(
            seeded_anchor_variable(&node_scan(Some("Person"))),
            Some("n")
        );
        assert_eq!(seeded_anchor_variable(&index_scan()), Some("n"));
        assert_eq!(
            seeded_anchor_variable(&PlanOp::PropertyFilter {
                predicates: Vec::new(),
                stage: 0,
            }),
            None
        );
    }

    fn labeled(variable: &str) -> PlanOp {
        PlanOp::NodeScan {
            variable: variable.into(),
            label: Some(NodeLabelRef::from("L")),
            property_projection: None,
        }
    }

    fn product(left: Vec<PlanOp>, right: Vec<PlanOp>) -> PlanOp {
        PlanOp::CartesianProduct { left, right }
    }

    fn row_binding(names: &[&str]) -> PlanRow {
        let mut row = PlanRow::new();
        for (i, name) in names.iter().enumerate() {
            row.introduce(
                (*name).to_owned(),
                crate::plan::PlanBinding::Vertex(gleaph_graph_kernel::entry::VertexId::from(
                    i as u32,
                )),
            )
            .expect("fresh test binding");
        }
        row
    }

    /// `MATCH (g0:L), (g1:L), (g2:L)`, nested left-deep.
    fn three_patterns() -> Vec<PlanOp> {
        vec![product(
            vec![product(vec![labeled("g0")], vec![labeled("g1")])],
            vec![labeled("g2")],
        )]
    }

    #[test]
    fn router_seed_replaces_an_anchor_nested_in_a_left_deep_product() {
        let ops = three_patterns();
        let seeded = SeededPlan::router_seed(&ops, vec![row_binding(&["g0"])]);
        assert_eq!(
            format!("{:?}", seeded.replaced_anchors()),
            format!("{:?}", [&labeled("g0")])
        );
        assert_eq!(
            format!("{:?}", seeded.ops()),
            format!(
                "{:?}",
                [product(
                    vec![product(Vec::new(), vec![labeled("g1")])],
                    vec![labeled("g2")],
                )]
            )
        );
    }

    #[test]
    fn a_seeded_product_still_walks_from_its_place_in_the_plan() {
        let ops = three_patterns();
        let mut seeded = SeededPlan::router_seed(&ops, vec![row_binding(&["g0"])]).walking(&ops);
        assert!(
            seeded.take_walk().is_some_and(|walk| walk.base == 0),
            "seed rows replaced an anchor inside the product's arms, not the plan's ops"
        );
    }

    #[test]
    fn router_seed_replaces_anchors_in_every_arm_the_rows_bind() {
        let ops = three_patterns();
        let seeded = SeededPlan::router_seed(&ops, vec![row_binding(&["g0", "g1", "g2"])]);
        assert_eq!(
            format!("{:?}", seeded.replaced_anchors()),
            format!("{:?}", [&labeled("g0"), &labeled("g1"), &labeled("g2")])
        );
        assert_eq!(
            format!("{:?}", seeded.ops()),
            format!(
                "{:?}",
                [product(vec![product(Vec::new(), Vec::new())], Vec::new())]
            )
        );
    }

    #[test]
    fn router_seed_keeps_an_anchor_some_row_leaves_unbound() {
        let ops = vec![labeled("g0"), labeled("g1")];
        let seeded =
            SeededPlan::router_seed(&ops, vec![row_binding(&["g0", "g1"]), row_binding(&["g0"])]);
        assert_eq!(
            format!("{:?}", seeded.replaced_anchors()),
            format!("{:?}", [&labeled("g0")])
        );
        assert_eq!(
            format!("{:?}", seeded.ops()),
            format!("{:?}", [labeled("g1")])
        );
    }

    #[test]
    fn plain_rows_replace_nothing() {
        let ops = three_patterns();
        let seeded = SeededPlan::plain(&ops, vec![row_binding(&["g0", "g1", "g2"])]);
        assert!(seeded.replaced_anchors().is_empty());
        assert_eq!(
            format!("{:?}", seeded.ops()),
            format!("{:?}", ops.as_slice())
        );
    }

    #[test]
    fn an_empty_router_seed_replaces_every_leading_anchor() {
        let ops = three_patterns();
        let seeded = SeededPlan::router_seed(&ops, Vec::new());
        assert_eq!(
            format!("{:?}", seeded.replaced_anchors().len()),
            format!("{:?}", 3)
        );
    }
}
