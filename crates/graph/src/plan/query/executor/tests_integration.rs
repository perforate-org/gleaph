//! Cross-cutting planner integration tests.

use super::test_support::*;
use gleaph_graph_kernel::plan_exec::{ResolvedLabelTable, ResolvedPropertyTable};
use leaph_gql::Value;

#[test]
fn explicit_empty_resolved_table_fails_labeled_node_scan() {
    let store = GraphStore::new();
    let plan = plan_gql("MATCH (n:MissingNodeLabel) RETURN n");
    let err = store
        .execute_plan_query(
            &plan,
            &params(),
            GqlExecutionContext {
                caller: None,
                resolved_labels: Some(
                    gleaph_graph_kernel::name_index::LabelIndex::try_from(
                        ResolvedLabelTable::default(),
                    )
                    .expect("labels"),
                ),
                resolved_properties: Some(
                    gleaph_graph_kernel::name_index::PropertyIndex::try_from(
                        ResolvedPropertyTable::default(),
                    )
                    .expect("properties"),
                ),
                vertex_columns: Vec::new(),
                element_id_encoding_key: None,
                unique_claims: Vec::new(),
                constrained_properties: Vec::new(),
                local_unique_claims: Vec::new(),
                local_constrained_properties: Vec::new(),
                resolved_search: None,
                write_journal: true,
                page: None,
                union_arms_read: 0,
            },
        )
        .expect_err("missing resolved node label must fail");
    assert!(matches!(
        err,
        PlanQueryError::MissingResolvedLabel {
            namespace: "node",
            name
        } if name == "MissingNodeLabel"
    ));
}

#[test]
fn explicit_empty_resolved_table_fails_labeled_expand() {
    let store = GraphStore::new();
    let a = store.insert_vertex().expect("insert source");
    let mut row = PlanRow::new();
    row.introduce("a".to_owned(), PlanBinding::Vertex(a))
        .expect("fresh test binding");
    let parameters = params();
    let ctx = ExecuteCtx::new(
        &store,
        &parameters,
        None,
        GqlExecutionContext {
            caller: None,
            resolved_labels:
                Some(
                    gleaph_graph_kernel::name_index::LabelIndex::try_from(
                        ResolvedLabelTable::default(),
                    )
                    .expect("labels"),
                ),
            resolved_properties: Some(
                gleaph_graph_kernel::name_index::PropertyIndex::try_from(
                    ResolvedPropertyTable::default(),
                )
                .expect("properties"),
            ),
            vertex_columns: Vec::new(),
            element_id_encoding_key: None,
            unique_claims: Vec::new(),
            constrained_properties: Vec::new(),
            local_unique_claims: Vec::new(),
            local_constrained_properties: Vec::new(),
            resolved_search: None,
            write_journal: true,
            page: None,
            union_arms_read: 0,
        },
    );
    // The entry takes the op it is executing.
    let op = PlanOp::ExpandFilter {
        ordered_by: None,
        src: "a".into(),
        edge: "e".into(),
        dst: "b".into(),
        direction: EdgeDirection::PointingRight,
        label: Some("MissingEdgeLabel".into()),
        label_expr: None,
        var_len: None,
        indexed_edge_equality: None,
        edge_inline_property_predicate: None,
        edge_inline_vector_predicate: None,
        dst_filter: Vec::new(),
        edge_property_projection: None,
        dst_property_projection: None,
        hop_aux_binding: None,
        emit_edge_binding: true,
        near_group_var: None,
        far_group_var: None,
        path_var: None,
        emit_path_binding: false,
    };
    let err = pollster::block_on(execute_expand(
        &op,
        &ctx,
        vec![row],
        &[],
        super::expand::ForeignDsts::Here,
    ))
    .expect_err("missing resolved edge label must fail");
    assert!(matches!(
        err,
        PlanQueryError::MissingResolvedLabel {
            namespace: "edge",
            name
        } if name == "MissingEdgeLabel"
    ));
}

#[test]
fn mandatory_node_only_match_after_optional_miss_drops_null_rows() {
    let store = GraphStore::new();
    store
        .insert_vertex_named(["OptLabelA"], Vec::<(&str, Value)>::new())
        .expect("insert a");
    store
        .insert_vertex_named(["OptLabelB"], Vec::<(&str, Value)>::new())
        .expect("insert b");
    let gql = "MATCH (a:OptLabelA) OPTIONAL MATCH (a)-[e:OptLabelRel]->(b:OptLabelB) \
               MATCH (b:OptLabelB) RETURN b";
    let plan = plan_gql(gql);
    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("mandatory node-only match after optional miss");
    assert!(
        result.rows.is_empty(),
        "null optional binding must fail mandatory labeled node match: {:?}",
        result.rows
    );
}

#[test]
fn optional_miss_fails_labeled_node_only_match() {
    let store = GraphStore::new();
    store
        .insert_vertex_named(["OptMissA"], Vec::<(&str, Value)>::new())
        .expect("insert a");
    crate::test_labels::edge_label_id_for_name("OptMissRel");
    let gql = "MATCH (a:OptMissA) OPTIONAL MATCH (a)-[e:OptMissRel]->(b:OptMissB) \
               MATCH (b:OptMissB) RETURN b";
    let plan = plan_gql(gql);
    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("optional miss labeled match");
    assert!(
        result.rows.is_empty(),
        "optional miss must drop rows on mandatory labeled node-only match: {:?}",
        result.rows
    );
}
