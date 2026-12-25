//! The one owner of a physical plan's nested sub-plan edges.
//!
//! `UseGraph`, `OptionalMatch`, `SemiApply`, `InlineProcedureCall`, set operations and
//! joins all carry nested `PlanOp` slices. Walkers that re-encode this list drift: a newly
//! nested segment becomes invisible to one analyzer but visible to another. Every Router
//! walker now asks this module for the children, and decides the policy for each edge itself
//! (for example, authz deliberately stays blind to `SemiApply` policy machinery).

use leaph_gql_planner::PlanOp;

/// Whether `ops`, or a sub-plan nested anywhere in them, has an op for which `matches` holds.
pub(crate) fn any_op(ops: &[PlanOp], matches: &impl Fn(&PlanOp) -> bool) -> bool {
    ops.iter().any(|op| {
        if matches(op) {
            return true;
        }
        let mut found = false;
        for_each_child(op, |child| found |= any_op(child, matches));
        found
    })
}

/// Calls `f` for every direct nested sub-plan slice of `op`.
pub(crate) fn for_each_child<'a>(op: &'a PlanOp, mut f: impl FnMut(&'a [PlanOp])) {
    match op {
        PlanOp::UseGraph {
            sub_plan: Some(sub),
            ..
        } => f(sub),
        PlanOp::HashJoin { left, right, .. } | PlanOp::CartesianProduct { left, right } => {
            f(left);
            f(right);
        }
        PlanOp::SetOperation { right, .. } => f(right.ops()),
        PlanOp::OptionalMatch { sub_plan } => f(sub_plan),
        PlanOp::Merge {
            matcher,
            on_match,
            on_create,
            ..
        } => {
            f(matcher);
            f(on_match);
            f(on_create);
        }
        PlanOp::InlineProcedureCall { sub_plan, .. } => f(sub_plan.ops()),
        PlanOp::SemiApply { sub_plan, .. } => f(sub_plan),
        _ => {}
    }
}

/// Mutable counterpart of [`for_each_child`], for lowering passes.
pub(crate) fn for_each_child_mut(op: &mut PlanOp, mut f: impl FnMut(&mut Vec<PlanOp>)) {
    match op {
        PlanOp::UseGraph {
            sub_plan: Some(sub),
            ..
        } => f(sub),
        PlanOp::HashJoin { left, right, .. } | PlanOp::CartesianProduct { left, right } => {
            f(left);
            f(right);
        }
        PlanOp::SetOperation { right, .. } => f(right.ops_mut()),
        PlanOp::OptionalMatch { sub_plan } => f(sub_plan),
        PlanOp::Merge {
            matcher,
            on_match,
            on_create,
            ..
        } => {
            f(matcher);
            f(on_match);
            f(on_create);
        }
        PlanOp::InlineProcedureCall { sub_plan, .. } => f(sub_plan.ops_mut()),
        PlanOp::SemiApply { sub_plan, .. } => f(sub_plan),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use leaph_gql_planner::plan::MergeBy;

    fn child_of(op: &PlanOp) -> Vec<usize> {
        let mut lengths = Vec::new();
        for_each_child(op, |child| lengths.push(child.len()));
        lengths
    }

    #[test]
    fn every_nested_plan_edge_is_enumerated() {
        let leaf = PlanOp::Filter {
            condition: leaph_gql::ast::Expr::var("x"),
        };
        assert_eq!(
            child_of(&PlanOp::UseGraph {
                graph_name: vec!["g".into()],
                sub_plan: Some(vec![leaf.clone()]),
            }),
            vec![1]
        );
        assert_eq!(
            child_of(&PlanOp::OptionalMatch {
                sub_plan: vec![leaf.clone()],
            }),
            vec![1]
        );
        assert_eq!(
            child_of(&PlanOp::SemiApply {
                source: "x".into(),
                hops: Vec::new(),
                terminal_predicates: Vec::new(),
                sub_plan: vec![leaf.clone()],
            }),
            vec![1]
        );
        assert_eq!(
            child_of(&PlanOp::CartesianProduct {
                left: vec![leaf.clone()],
                right: vec![leaf.clone(), leaf.clone()],
            }),
            vec![1, 2]
        );
        assert_eq!(
            child_of(&PlanOp::Merge {
                by: MergeBy::Pattern,
                matcher: vec![leaf.clone()],
                on_match: Vec::new(),
                on_create: vec![leaf.clone(), leaf],
            }),
            vec![1, 0, 2]
        );
    }

    #[test]
    fn any_op_looks_into_nested_plans() {
        let merge = PlanOp::Merge {
            by: MergeBy::Pattern,
            matcher: Vec::new(),
            on_match: Vec::new(),
            on_create: Vec::new(),
        };
        let is_merge = |op: &PlanOp| matches!(op, PlanOp::Merge { .. });
        let nested = vec![PlanOp::UseGraph {
            graph_name: vec!["g".into()],
            sub_plan: Some(vec![PlanOp::OptionalMatch {
                sub_plan: vec![merge],
            }]),
        }];
        assert!(any_op(&nested, &is_merge));
        assert!(!any_op(&nested, &|op| matches!(op, PlanOp::Filter { .. })));
    }
}
