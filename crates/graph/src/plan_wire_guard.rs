//! Defense-in-depth checks for router-delivered [`PhysicalPlan`] wire blobs.

use gleaph_graph_kernel::plan_exec::{GqlExecutionMode, SeedBindingsWire};
use leaph_gql_planner::PhysicalPlan;
use leaph_gql_planner::plan::PlanOp;

/// Wire plan validation failure (mapped to [`crate::gql_run::GqlRunError`] at the boundary).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanWireGuardError(pub String);

impl std::fmt::Display for PlanWireGuardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for PlanWireGuardError {}

/// Whether any statement plan in the bundle contains a DML operator.
pub fn bundle_contains_dml(plans: &[PhysicalPlan]) -> bool {
    plans.iter().any(PhysicalPlan::has_dml)
}

/// `GPL` bundle `requires_write_path` header must match actual plan operators.
pub fn validate_plan_bundle_write_flag(
    plans: &[PhysicalPlan],
    bundle_requires_write: bool,
) -> Result<(), PlanWireGuardError> {
    let plan_has_dml = bundle_contains_dml(plans);
    if bundle_requires_write != plan_has_dml {
        return Err(PlanWireGuardError(format!(
            "plan bundle write flag ({bundle_requires_write}) does not match plan DML content ({plan_has_dml})"
        )));
    }
    Ok(())
}

/// Query / composite-query execution must not run graph mutations.
pub fn ensure_query_path_has_no_dml(plans: &[PhysicalPlan]) -> Result<(), PlanWireGuardError> {
    if bundle_contains_dml(plans) {
        return Err(PlanWireGuardError(
            "DML operators are not allowed on the query execution path".into(),
        ));
    }
    Ok(())
}

/// Enforce IC execution mode against decoded plans (after bundle flag validation).
pub fn ensure_execution_mode_matches_plans(
    mode: GqlExecutionMode,
    plans: &[PhysicalPlan],
) -> Result<(), PlanWireGuardError> {
    let plan_has_dml = bundle_contains_dml(plans);
    match mode {
        GqlExecutionMode::Query => {
            if plan_has_dml {
                Err(PlanWireGuardError(
                    "DML plan cannot run on query path; use execute_plan_update".into(),
                ))
            } else {
                Ok(())
            }
        }
        GqlExecutionMode::Update => {
            if plan_has_dml {
                Ok(())
            } else {
                Err(PlanWireGuardError(
                    "read-only plan cannot run on update path; use execute_plan_query".into(),
                ))
            }
        }
    }
}

fn is_leading_seed_skippable_op(op: &PlanOp) -> bool {
    crate::plan::seed_anchor::is_seed_skippable_anchor(op)
        || matches!(op, PlanOp::PropertyFilter { .. })
}

fn plan_requires_router_seeds(plan: &PhysicalPlan) -> bool {
    plan.ops()
        .iter()
        .take_while(|op| is_leading_seed_skippable_op(op))
        .any(crate::plan::seed_anchor::is_seed_skippable_anchor)
}

fn seeds_are_effective(seeds: Option<&SeedBindingsWire>) -> bool {
    seeds.is_some_and(|wire| match wire {
        SeedBindingsWire::Relation(relation) => {
            !relation.rows.is_empty()
                || relation.entries.iter().any(|entry| {
                    !entry.local_vertex_ids.is_empty() || !entry.local_edge_postings.is_empty()
                })
        }
        SeedBindingsWire::MutationTarget(_) | SeedBindingsWire::Walked(_) => true,
        // A MERGE share binds no anchor: its write's read prefix reads no graph (ADR 0170).
        SeedBindingsWire::Merging(_) => false,
    })
}

/// Federated graph shards must receive router `seed_bindings_blob` for index-anchor read plans.
pub fn ensure_federated_seeds_for_index_anchors(
    seeds: Option<&SeedBindingsWire>,
    federation_configured: bool,
    plans: &[PhysicalPlan],
) -> Result<(), PlanWireGuardError> {
    if !federation_configured || seeds_are_effective(seeds) {
        return Ok(());
    }
    if plans.iter().any(plan_requires_router_seeds) {
        return Err(PlanWireGuardError(
            "unsupported plan query operator: IndexScan(no index client)".into(),
        ));
    }
    Ok(())
}

/// Exact-target receipts count one property mutation input, not arbitrary GQL output rows.
/// Keep this lane single-plan/single-binding and leave ordinary zero-match GQL unchanged.
pub(crate) fn validate_mutation_target_plan(
    plans: &[PhysicalPlan],
    target: &gleaph_graph_kernel::plan_exec::SeedVertexBinding,
) -> Result<(), PlanWireGuardError> {
    use leaph_gql_planner::plan::{RemovePlanItem, SetPlanItem};
    let mutation_start = plans
        .first()
        .and_then(|plan| plan.ops().iter().position(PlanOp::is_dml));
    let valid = plans.len() == 1
        && plans[0].has_dml()
        && matches!(plans[0].ops().first(), Some(PlanOp::NodeScan { variable, label: Some(_), .. }) if variable.as_ref() == target.variable)
        && plans[0].ops()[1..]
            .iter()
            .enumerate()
            .all(|(index, op)| match op {
                PlanOp::PropertyFilter { .. } => {
                    mutation_start.is_some_and(|start| index + 1 < start)
                }
                PlanOp::Project { .. } => index + 2 == plans[0].ops().len(),
                PlanOp::SetProperties { items } => items.iter().all(|item| {
                    matches!(item,
                SetPlanItem::Property { variable, .. } if variable.as_ref() == target.variable)
                }),
                PlanOp::RemoveProperties { items } => items.iter().all(|item| {
                    matches!(item,
                RemovePlanItem::Property { variable, .. } if variable.as_ref() == target.variable)
                }),
                _ => false,
            });
    if valid {
        Ok(())
    } else {
        Err(PlanWireGuardError(
            "mutation_target requires one labeled SET/REMOVE property plan".into(),
        ))
    }
}

/// Full wire-plan gate used by [`crate::gql_run::run_wire_plans`].
pub fn validate_wire_plan_execution(
    mode: GqlExecutionMode,
    plans: &[PhysicalPlan],
    bundle_requires_write: bool,
) -> Result<(), PlanWireGuardError> {
    validate_plan_bundle_write_flag(plans, bundle_requires_write)?;
    match mode {
        GqlExecutionMode::Query => ensure_query_path_has_no_dml(plans)?,
        GqlExecutionMode::Update => {}
    }
    ensure_execution_mode_matches_plans(mode, plans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use leaph_gql_planner::plan::PlanOp;

    #[test]
    fn exact_vertex_guard_rejects_broad_or_cross_binding_mutations() {
        use leaph_gql_planner::plan::RemovePlanItem;
        let target = gleaph_graph_kernel::plan_exec::SeedVertexBinding {
            variable: "v".into(),
            local_vertex_id: 7,
            required_vertex_label_ids: Vec::new(),
        };
        let scan = PlanOp::NodeScan {
            variable: "v".into(),
            label: Some("Person".into()),
            property_projection: None,
        };
        let remove = PlanOp::RemoveProperties {
            items: vec![RemovePlanItem::Property {
                variable: "v".into(),
                property: "nick".into(),
            }],
        };
        let valid = PhysicalPlan::from_ops(vec![scan.clone(), remove.clone()]);
        assert!(validate_mutation_target_plan(std::slice::from_ref(&valid), &target).is_ok());
        let expected = "mutation_target requires one labeled SET/REMOVE property plan";
        assert_eq!(
            validate_mutation_target_plan(&[valid.clone(), valid], &target)
                .unwrap_err()
                .0,
            expected
        );
        for ops in [
            vec![scan.clone()],
            vec![
                scan.clone(),
                PlanOp::DeleteVertex {
                    variable: "v".into(),
                },
            ],
            vec![
                scan.clone(),
                PlanOp::RemoveProperties {
                    items: vec![RemovePlanItem::Label {
                        variable: "v".into(),
                        label: "Person".into(),
                    }],
                },
            ],
            vec![
                scan.clone(),
                PlanOp::RemoveProperties {
                    items: vec![RemovePlanItem::Property {
                        variable: "other".into(),
                        property: "nick".into(),
                    }],
                },
            ],
            vec![scan.clone(), scan, remove],
        ] {
            assert_eq!(
                validate_mutation_target_plan(&[PhysicalPlan::from_ops(ops)], &target)
                    .unwrap_err()
                    .0,
                expected
            );
        }
    }

    fn plan_with_dml() -> PhysicalPlan {
        PhysicalPlan::from_ops(vec![PlanOp::DeleteVertex {
            variable: "n".into(),
        }])
    }

    fn read_only_plan() -> PhysicalPlan {
        PhysicalPlan::from_ops(vec![PlanOp::NodeScan {
            variable: "n".into(),
            label: None,
            property_projection: None,
        }])
    }

    #[test]
    fn rejects_mismatched_bundle_flag() {
        let err =
            validate_plan_bundle_write_flag(&[plan_with_dml()], false).expect_err("flag mismatch");
        assert!(err.0.contains("does not match"));
    }

    #[test]
    fn rejects_dml_on_query_path() {
        let err = validate_wire_plan_execution(GqlExecutionMode::Query, &[plan_with_dml()], true)
            .expect_err("dml on query");
        assert!(err.0.contains("query execution path"));
    }

    #[test]
    fn accepts_read_only_on_query_path() {
        validate_wire_plan_execution(GqlExecutionMode::Query, &[read_only_plan()], false)
            .expect("ok");
    }

    #[test]
    fn rejects_unseeded_federated_index_scan() {
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::IndexScan {
                variable: "n".into(),
                property: "age".into(),
                value: leaph_gql_planner::plan::ScanValue::Literal(leaph_gql::Value::Int64(5)),
                cmp: leaph_gql::ast::CmpOp::Eq,
                property_projection: None,
                ordered_by_sort: None,
            },
            PlanOp::Project {
                columns: vec![leaph_gql_planner::plan::ProjectColumn {
                    expr: leaph_gql::ast::Expr::var("n"),
                    alias: Some("n".into()),
                }],
                distinct: false,
            },
        ]);
        let err = ensure_federated_seeds_for_index_anchors(None, true, std::slice::from_ref(&plan))
            .expect_err("missing seeds");
        assert!(err.0.contains("IndexScan(no index client)"));
    }

    #[test]
    fn accepts_unseeded_federated_cartesian_product_of_label_scans() {
        // Disconnected MATCH paths are planned as a CartesianProduct of independent
        // leading scans. The federated guard must not reject the top-level join operator.
        let plan = PhysicalPlan::from_ops(vec![
            PlanOp::CartesianProduct {
                left: vec![PlanOp::NodeScan {
                    variable: "a".into(),
                    label: Some("Post".into()),
                    property_projection: None,
                }],
                right: vec![PlanOp::NodeScan {
                    variable: "b".into(),
                    label: Some("Topic".into()),
                    property_projection: None,
                }],
            },
            PlanOp::Project {
                columns: vec![],
                distinct: false,
            },
        ]);
        ensure_federated_seeds_for_index_anchors(None, true, std::slice::from_ref(&plan))
            .expect("cartesian product of label scans should pass federated seed guard");
    }

    #[test]
    fn accepts_unseeded_federated_node_scan_without_label() {
        ensure_federated_seeds_for_index_anchors(None, true, &[read_only_plan()]).expect("ok");
    }

    #[test]
    fn conditional_index_scan_is_not_a_router_seed_anchor() {
        // The conditional scan may fall back to a full scan, so Router cannot build a bounded
        // seed for it. The federated guard must not demand seeds that the Router cannot produce.
        let plan = PhysicalPlan::from_ops(vec![PlanOp::ConditionalIndexScan {
            candidates: Vec::new(),
            fallback_label: None,
            fallback_variable: "n".into(),
            property_projection: None,
        }]);
        ensure_federated_seeds_for_index_anchors(None, true, std::slice::from_ref(&plan))
            .expect("conditional scan must not require Router seeds");
    }
}
