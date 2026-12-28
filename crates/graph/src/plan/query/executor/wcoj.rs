//! Worst-case optimal join for simple cyclic patterns (e.g. triangles).

use gleaph_graph_kernel::entry::EdgeLabelId;
use gleaph_graph_kernel::entry::VertexId;
use leaph_gql_planner::plan::{Str, WcojEdge};

use crate::facade::topology::FarEnds;

use super::bindings::{EdgeBinding, hop_aux_scalar};
use super::context::ExecuteCtx;
use super::expand::{
    ExpandDst, edge_binding_matches_label_expr, expand_candidates_for_expand_op_into,
    expand_dst_binding,
};
use super::{PlanBinding, row_matches_all};
use crate::gql_execution_context::GqlExecutionContext;
use crate::plan::query::error::PlanQueryError;
use crate::plan::query::row::{Bound, PlanRow};

fn ensure_wcoj_supported(edges: &[WcojEdge]) -> Result<(), PlanQueryError> {
    for edge in edges {
        if edge.var_len.is_some() {
            return Err(PlanQueryError::UnsupportedOp(
                "WorstCaseOptimalJoin.var_len",
            ));
        }
    }
    Ok(())
}

fn resolve_edge_label_id(
    execution: &GqlExecutionContext,
    edge: &WcojEdge,
) -> Result<Option<EdgeLabelId>, PlanQueryError> {
    if edge.label_expr.is_some() {
        return Ok(None);
    }
    match edge.label.as_deref() {
        Some(label) => execution
            .resolved_edge_label_id(label)
            .map(Some)
            .ok_or_else(|| PlanQueryError::MissingResolvedLabel {
                namespace: "edge",
                name: label.to_owned(),
            }),
        None => Ok(None),
    }
}

fn single_hop_candidates(
    ctx: &ExecuteCtx<'_>,
    row: &PlanRow,
    edge: &WcojEdge,
    src_id: VertexId,
    required_dst: Option<VertexId>,
) -> Result<Vec<(VertexId, EdgeBinding)>, PlanQueryError> {
    let label_id = resolve_edge_label_id(&ctx.execution, edge)?;
    let mut candidates = Vec::new();
    expand_candidates_for_expand_op_into(
        crate::plan::query::executor::expand::CandidateScan {
            store: ctx.store,
            execution: &ctx.execution,
            src_id,
            direction: edge.direction,
            far_ends: required_dst.map_or_else(|| row.far_ends(edge.dst.as_ref()), FarEnds::Only),
        },
        crate::plan::query::executor::expand::CandidateFilters {
            indexed_edge_equality: edge.indexed_edge_equality.as_ref(),
            edge_inline_property_predicate: None,
            edge_inline_vector_predicate: None,
            parameters: ctx.parameters,
        },
        label_id,
        edge.label_expr.as_ref(),
        &mut candidates,
    )?;
    let mut out = Vec::new();
    for (edge_dst, edge_binding) in candidates {
        if let Some(expr) = edge.label_expr.as_ref()
            && !edge_binding_matches_label_expr(&ctx.execution, expr, &edge_binding)
        {
            continue;
        }
        let ExpandDst::Local(dst_id) = edge_dst else {
            continue;
        };
        if required_dst.is_some_and(|required| required != dst_id) {
            continue;
        }
        if !row.admits_vertex(edge.dst.as_ref(), edge_dst) {
            continue;
        }
        out.push((dst_id, edge_binding));
    }
    Ok(out)
}

fn bind_wcoj_hop(
    store: &crate::facade::GraphStore,
    execution: &GqlExecutionContext,
    row: &PlanRow,
    edge: &WcojEdge,
    dst_id: VertexId,
    edge_binding: EdgeBinding,
) -> Result<Option<PlanRow>, PlanQueryError> {
    let dst = ExpandDst::Local(dst_id);
    let dst_binding = expand_dst_binding(store, execution, dst, None)?;
    let mut updates = vec![
        (edge.dst.as_ref(), Bound::vertex(dst, dst_binding)),
        (
            edge.variable.as_ref(),
            PlanBinding::Edge(edge_binding.clone()).into(),
        ),
    ];
    if let Some(hop_key) = edge.hop_aux_binding.as_deref() {
        updates.push((
            hop_key,
            PlanBinding::Value(hop_aux_scalar(&edge_binding)).into(),
        ));
    }
    Ok(row.bind(updates))
}

fn wcoj_search(
    ctx: &ExecuteCtx<'_>,
    partial_row: &PlanRow,
    edges: &[WcojEdge],
    hop: usize,
    anchor_vertex: VertexId,
    out: &mut Vec<PlanRow>,
) -> Result<(), PlanQueryError> {
    let edge = &edges[hop];
    let is_closing = hop + 1 == edges.len();
    let Some(src_id) = vertex_id_from_row(partial_row, edge.src.as_ref())? else {
        return Ok(());
    };
    let required_dst = is_closing.then_some(anchor_vertex);
    let candidates = single_hop_candidates(ctx, partial_row, edge, src_id, required_dst)?;
    let evaluator = ctx.expr_evaluator(None);
    for (dst_id, edge_binding) in candidates {
        let Some(expanded) = bind_wcoj_hop(
            ctx.store,
            &ctx.execution,
            partial_row,
            edge,
            dst_id,
            edge_binding,
        )?
        else {
            continue;
        };
        if !row_matches_all(&evaluator, &expanded, &edge.dst_filter)? {
            continue;
        }
        if is_closing {
            out.push(expanded);
        } else {
            wcoj_search(ctx, &expanded, edges, hop + 1, anchor_vertex, out)?;
        }
    }
    Ok(())
}

fn vertex_id_from_row(row: &PlanRow, key: &str) -> Result<Option<VertexId>, PlanQueryError> {
    match row.get(key) {
        Some(PlanBinding::Vertex(id)) => Ok(Some(*id)),
        Some(PlanBinding::RemoteVertex(_)) => Err(PlanQueryError::UnsupportedOp(
            "WorstCaseOptimalJoin.remote_vertex",
        )),
        None => Ok(None),
        Some(binding) => Err(PlanQueryError::InvalidExpressionValue {
            expression: format!("WCOJ expected vertex binding for {key}, got {binding:?}"),
        }),
    }
}

pub(crate) async fn execute_wcoj(
    ctx: &ExecuteCtx<'_>,
    rows: Vec<PlanRow>,
    _variables: &[Str],
    edges: &[WcojEdge],
) -> Result<Vec<PlanRow>, PlanQueryError> {
    ensure_wcoj_supported(edges)?;
    if edges.is_empty() {
        return Ok(Vec::new());
    }

    let mut out = Vec::new();
    for row in rows {
        let anchor_vertex = match vertex_id_from_row(&row, edges[0].src.as_ref())? {
            Some(id) => id,
            None => continue,
        };
        wcoj_search(ctx, &row, edges, 0, anchor_vertex, &mut out)?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use leaph_gql_planner::plan::PlanOp;

    fn install_wcoj_triangle(
        store: &GraphStore,
        inline_property_bytes: &[u8],
    ) -> (VertexId, VertexId, VertexId) {
        use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
        let label_id = crate::test_labels::edge_label_id_for_name("WcojTriRel");
        crate::test_labels::install_test_edge_inline_property_profile(
            label_id,
            EdgeInlinePropertyProfile {
                byte_width: 2,
                encoding: EdgeInlinePropertyEncoding::RawU16,
            },
        );
        let a = store
            .insert_vertex_named(["WcojTriNode"], Vec::<(&str, Value)>::new())
            .expect("a");
        let b = store
            .insert_vertex_named(["WcojTriNode"], Vec::<(&str, Value)>::new())
            .expect("b");
        let c = store
            .insert_vertex_named(["WcojTriNode"], Vec::<(&str, Value)>::new())
            .expect("c");
        store
            .insert_directed_edge_with_inline_property_bytes(
                a,
                b,
                Some(label_id),
                inline_property_bytes,
            )
            .expect("a-b");
        store
            .insert_directed_edge_with_inline_property_bytes(
                b,
                c,
                Some(label_id),
                inline_property_bytes,
            )
            .expect("b-c");
        store
            .insert_directed_edge_with_inline_property_bytes(
                c,
                a,
                Some(label_id),
                inline_property_bytes,
            )
            .expect("c-a");
        (a, b, c)
    }

    #[test]
    fn wcoj_triangle_finds_directed_cycle() {
        let store = GraphStore::new();
        let inline_property_bytes = 3u16.to_le_bytes();
        install_wcoj_triangle(&store, &inline_property_bytes);
        let plan = plan_gql(
            "MATCH (a:WcojTriNode)-[:WcojTriRel]->(b:WcojTriNode)-[:WcojTriRel]->(c:WcojTriNode)-[:WcojTriRel]->(a) \
             RETURN a",
        );
        assert!(
            plan.ops()
                .iter()
                .any(|op| matches!(op, PlanOp::WorstCaseOptimalJoin { .. })),
            "expected WCOJ plan, ops={:?}",
            plan.ops()
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("wcoj triangle");
        assert!(
            !result.rows.is_empty(),
            "expected at least one triangle row"
        );
    }

    #[test]
    fn wcoj_triangle_hop_aux_returns_referenced_edge_inline_property() {
        let store = GraphStore::new();
        let inline_property_bytes = 9u16.to_le_bytes();
        install_wcoj_triangle(&store, &inline_property_bytes);
        let plan = plan_gql(
            "MATCH (a:WcojTriNode)-[e1:WcojTriRel]->(b:WcojTriNode)-[e2:WcojTriRel]->(c:WcojTriNode)-[e3:WcojTriRel]->(a) \
             RETURN e1__hop_aux AS aux",
        );
        let hop_aux = plan.ops().iter().find_map(|op| match op {
            PlanOp::WorstCaseOptimalJoin { edges, .. } => edges
                .iter()
                .find(|e| &*e.variable == "e1")
                .and_then(|e| e.hop_aux_binding.clone()),
            _ => None,
        });
        assert_eq!(hop_aux.as_deref(), Some("e1__hop_aux"));

        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("wcoj hop_aux");
        assert!(!result.rows.is_empty());
        assert!(
            result
                .rows
                .iter()
                .all(|row| row.get("aux") == Some(&Value::Bytes(inline_property_bytes.to_vec()))),
            "rows={:?}",
            result.rows
        );
    }

    /// The closing hop binds each parallel edge back to the anchor, and only those: the closing
    /// vertex's edges elsewhere close nothing.
    #[test]
    fn wcoj_closing_hop_binds_every_parallel_edge_to_the_anchor() {
        let store = GraphStore::new();
        let (a, _, c) = install_wcoj_triangle(&store, &3u16.to_le_bytes());
        let label_id = crate::test_labels::edge_label_id_for_name("WcojTriRel");
        store
            .insert_directed_edge_with_inline_property_bytes(
                c,
                a,
                Some(label_id),
                &1u16.to_le_bytes(),
            )
            .expect("parallel c-a");
        for _ in 0..3 {
            let elsewhere = store
                .insert_vertex_named(["WcojTriNode"], Vec::<(&str, Value)>::new())
                .expect("elsewhere");
            store
                .insert_directed_edge_with_inline_property_bytes(
                    c,
                    elsewhere,
                    Some(label_id),
                    &5u16.to_le_bytes(),
                )
                .expect("c-elsewhere");
        }
        let plan = plan_gql(
            "MATCH (a:WcojTriNode)-[e1:WcojTriRel]->(b:WcojTriNode)-[e2:WcojTriRel]->(c:WcojTriNode)-[e3:WcojTriRel]->(a) \
             RETURN e3__hop_aux AS aux",
        );
        assert!(
            plan.ops()
                .iter()
                .any(|op| matches!(op, PlanOp::WorstCaseOptimalJoin { .. }))
        );
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("wcoj parallel closing edges");
        // Each of the two triangles is found from each of its three corners, so `e3` is each
        // parallel edge once and a shared edge (value 3) four times.
        let mut closing: Vec<_> = result
            .rows
            .iter()
            .map(|row| match row.get("aux") {
                Some(Value::Bytes(bytes)) => u16::from_le_bytes([bytes[0], bytes[1]]),
                value => panic!("aux {value:?}"),
            })
            .collect();
        closing.sort_unstable();
        assert_eq!(closing, vec![1, 3, 3, 3, 3, 3]);
    }
}
