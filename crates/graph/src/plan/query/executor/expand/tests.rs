use super::super::test_support::*;
use super::execute_var_len_expand;
use super::predicates::{PreparedEdgeInlinePropertyPredicate, PreparedEdgeInlineVectorThreshold};
use crate::facade::topology::FarEnds;
use crate::federation::{TraversalExpandSource, resolve_traversal_expand_source};
use crate::plan::time::current_datetime_value;
use gleaph_graph_kernel::entry::{EdgeLabelId, EdgeOrientation};
use gleaph_graph_kernel::federation::{
    ElementIdEncodingKey, GlobalVertexId, LocalVertexId, ShardId,
};
use gleaph_graph_kernel::plan_exec::{ResolvedLabelTable, ResolvedVertexLabel};
use leaph_gql_planner::plan::{
    EdgeInlinePropertyPredicate, EdgeInlineVectorPredicate, EdgeVectorMetric,
};
use pollster;

#[test]
fn resolve_traversal_expand_source_rejects_foreign_authority() {
    let store = GraphStore::new();
    configure_test_federation(&store);
    let vertex = store.insert_vertex().expect("vertex");
    let foreign = GlobalVertexId::new(ShardId::new(1), LocalVertexId::new(u32::from(vertex)));

    let err = pollster::block_on(resolve_traversal_expand_source(
        &store,
        Some(&PlanBinding::RemoteVertex(foreign)),
        EdgeDirection::PointingRight,
    ))
    .expect_err("foreign placement");

    assert!(matches!(err, PlanQueryError::UnsupportedOp(_)));
}

#[test]
fn resolve_traversal_expand_source_uses_local_csr_for_remote_vertex_on_home_shard() {
    let store = GraphStore::new();
    configure_test_federation(&store);
    let vertex = store.insert_vertex().expect("vertex");
    let logical = store.global_vertex_id(vertex).expect("logical");

    let source = pollster::block_on(resolve_traversal_expand_source(
        &store,
        Some(&PlanBinding::RemoteVertex(logical)),
        EdgeDirection::PointingLeft,
    ))
    .expect("resolve");

    assert_eq!(source, Some(TraversalExpandSource::LocalCsr(vertex)));
}

#[test]
fn federated_var_len_rejects_peer_expand_source() {
    let store = GraphStore::new();
    configure_test_federation(&store);
    let vertex = store.insert_vertex().expect("vertex");
    let foreign = GlobalVertexId::new(ShardId::new(1), LocalVertexId::new(u32::from(vertex)));
    let mut seed = PlanRow::new();
    seed.introduce("a".to_owned(), PlanBinding::RemoteVertex(foreign))
        .expect("fresh test binding");

    let parameters = params();
    let ctx = ExecuteCtx::new(&store, &parameters, None, GqlExecutionContext::default());
    // The entry takes the op it is executing; the fixture states that op rather than its twenty arguments.
    let op = PlanOp::Expand {
        ordered_by: None,
        src: "a".into(),
        edge: "e".into(),
        dst: "b".into(),
        direction: EdgeDirection::PointingRight,
        label: None,
        label_expr: None,
        var_len: Some(VarLenSpec {
            min: 2,
            max: Some(2),
        }),
        indexed_edge_equality: None,
        edge_inline_property_predicate: None,
        edge_inline_vector_predicate: None,
        edge_property_projection: None,
        dst_property_projection: None,
        hop_aux_binding: None,
        emit_edge_binding: false,
        near_group_var: None,
        far_group_var: None,
        path_var: None,
        emit_path_binding: false,
    };
    let err = pollster::block_on(execute_var_len_expand(
        &op,
        &ctx,
        vec![seed],
        &[],
        super::VarLenCrossings::Stop,
    ))
    .expect_err("peer expand var_len source");

    assert!(matches!(err, PlanQueryError::UnsupportedOp(_)));
}

#[test]
fn executes_planner_one_hop_expand() {
    let store = GraphStore::new();
    let a = store
        .insert_vertex_named(
            ["PlannerQueryExpandSource"],
            [("name", Value::Text("Planner Expand Alice".into()))],
        )
        .expect("insert source");
    let b = store
        .insert_vertex_named(
            ["PlannerQueryExpandTarget"],
            [("name", Value::Text("Planner Expand Bob".into()))],
        )
        .expect("insert target");
    let unrelated = store
        .insert_vertex_named(
            ["PlannerQueryExpandTarget"],
            [("name", Value::Text("Planner Expand Carol".into()))],
        )
        .expect("insert unrelated target");
    store
        .insert_directed_edge_named(
            a,
            b,
            Some("PlannerQueryKnows"),
            [("since", Value::Int64(2026))],
        )
        .expect("insert matching edge");
    store
        .insert_directed_edge_named(
            a,
            unrelated,
            Some("PlannerQueryIgnores"),
            [("since", Value::Int64(2025))],
        )
        .expect("insert non-matching edge");
    let plan = plan_gql(
        "MATCH (a:PlannerQueryExpandSource)-[e:PlannerQueryKnows]->(b:PlannerQueryExpandTarget) \
             RETURN a.name AS a_name, b.name AS b_name, e.since AS since",
    );

    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("execute planned query");

    assert_eq!(result.rows.len(), 1);
    assert_eq!(
        result.rows[0].get("a_name"),
        Some(&Value::Text("Planner Expand Alice".into()))
    );
    assert_eq!(
        result.rows[0].get("b_name"),
        Some(&Value::Text("Planner Expand Bob".into()))
    );
    assert_eq!(result.rows[0].get("since"), Some(&Value::Int64(2026)));
}

#[test]
fn executes_planner_chained_expand_with_author_name() {
    let store = GraphStore::new();
    let feed = store
        .insert_vertex_named(["SocialDemoFeed"], [("demo_id", Value::Int64(16))])
        .expect("insert feed");
    let post = store
        .insert_vertex_named(
            ["SocialDemoPost"],
            [
                ("body", Value::Text("hello world".into())),
                ("created_at", current_datetime_value()),
            ],
        )
        .expect("insert post");
    let author = store
        .insert_vertex_named(["SocialDemoUser"], [("name", Value::Text("Alice".into()))])
        .expect("insert author");
    store
        .insert_directed_edge_named(
            post,
            feed,
            Some("SocialDemoInPublicFeed"),
            Vec::<(&str, Value)>::new(),
        )
        .expect("feed edge");
    store
        .insert_directed_edge_named(
            author,
            post,
            Some("SocialDemoPosted"),
            Vec::<(&str, Value)>::new(),
        )
        .expect("posted edge");

    let plan = plan_gql(
        "MATCH (feed:SocialDemoFeed {demo_id: 16})<-[:SocialDemoInPublicFeed]-(p:SocialDemoPost)<-[:SocialDemoPosted]-(author:SocialDemoUser) \
         RETURN author.name AS author_name, p.body AS body, p.created_at AS created_at LIMIT 20",
    );

    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("execute chained expand");

    assert_eq!(result.rows.len(), 1);
    assert_eq!(
        result.rows[0].get("author_name"),
        Some(&Value::Text("Alice".into()))
    );
    assert_eq!(
        result.rows[0].get("body"),
        Some(&Value::Text("hello world".into()))
    );
    assert!(
        matches!(
            result.rows[0].get("created_at"),
            Some(Value::DateTime(_, _))
        ),
        "expected DateTime created_at"
    );
}

#[test]
fn executes_planner_union_label_expr_expand() {
    let store = GraphStore::new();
    let a = store
        .insert_vertex_named(["UnionLabelExprSource"], Vec::<(&str, Value)>::new())
        .expect("insert source");
    let knows_target = store
        .insert_vertex_named(
            ["UnionLabelExprTarget"],
            [("name", Value::Text("Knows Bob".into()))],
        )
        .expect("insert knows target");
    let likes_target = store
        .insert_vertex_named(
            ["UnionLabelExprTarget"],
            [("name", Value::Text("Likes Carol".into()))],
        )
        .expect("insert likes target");
    let hates_target = store
        .insert_vertex_named(
            ["UnionLabelExprTarget"],
            [("name", Value::Text("Hates Dave".into()))],
        )
        .expect("insert hates target");
    store
        .insert_directed_edge_named(
            a,
            knows_target,
            Some("UnionLabelExprKnows"),
            Vec::<(&str, Value)>::new(),
        )
        .expect("knows edge");
    store
        .insert_directed_edge_named(
            a,
            likes_target,
            Some("UnionLabelExprLikes"),
            Vec::<(&str, Value)>::new(),
        )
        .expect("likes edge");
    store
        .insert_directed_edge_named(
            a,
            hates_target,
            Some("UnionLabelExprHates"),
            Vec::<(&str, Value)>::new(),
        )
        .expect("hates edge");

    let plan = plan_gql(
        "MATCH (a:UnionLabelExprSource)-/UnionLabelExprKnows|UnionLabelExprLikes/->\
             (b:UnionLabelExprTarget) RETURN b.name AS b_name ORDER BY b_name",
    );
    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("execute union label_expr expand");

    assert_eq!(result.rows.len(), 2);
    assert_eq!(
        result.rows[0].get("b_name"),
        Some(&Value::Text("Knows Bob".into()))
    );
    assert_eq!(
        result.rows[1].get("b_name"),
        Some(&Value::Text("Likes Carol".into()))
    );
}

#[test]
fn union_label_expr_edge_inline_property_predicate_fuses_per_label() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    use gleaph_graph_kernel::plan_exec::{
        ResolvedEdgeLabel, ResolvedLabelTable, ResolvedVertexLabel,
    };

    let a = store
        .insert_vertex_named(["UnionPayloadFusionA"], Vec::<(&str, Value)>::new())
        .expect("insert source");
    let knows_match = store
        .insert_vertex_named(
            ["UnionPayloadFusionTarget"],
            [("name", Value::Text("Knows match".into()))],
        )
        .expect("knows match");
    let knows_skip = store
        .insert_vertex_named(
            ["UnionPayloadFusionTarget"],
            [("name", Value::Text("Knows skip".into()))],
        )
        .expect("knows skip");
    let likes_match = store
        .insert_vertex_named(
            ["UnionPayloadFusionTarget"],
            [("name", Value::Text("Likes match".into()))],
        )
        .expect("likes match");
    let likes_skip = store
        .insert_vertex_named(
            ["UnionPayloadFusionTarget"],
            [("name", Value::Text("Likes skip".into()))],
        )
        .expect("likes skip");
    let knows_label = crate::test_labels::edge_label_id_for_name("UnionPayloadFusionKnows");
    let likes_label = crate::test_labels::edge_label_id_for_name("UnionPayloadFusionLikes");
    let profile = EdgeInlinePropertyProfile {
        byte_width: 2,
        encoding: EdgeInlinePropertyEncoding::RawU16,
    };
    for label_id in [knows_label, likes_label] {
        crate::test_labels::install_test_edge_inline_property_profile(label_id, profile.clone());
    }
    store
        .insert_directed_edge_with_inline_property_bytes(
            a,
            knows_match,
            Some(knows_label),
            &7u16.to_le_bytes(),
        )
        .unwrap();
    store
        .insert_directed_edge_with_inline_property_bytes(
            a,
            knows_skip,
            Some(knows_label),
            &9u16.to_le_bytes(),
        )
        .unwrap();
    store
        .insert_directed_edge_with_inline_property_bytes(
            a,
            likes_match,
            Some(likes_label),
            &7u16.to_le_bytes(),
        )
        .unwrap();
    store
        .insert_directed_edge_with_inline_property_bytes(
            a,
            likes_skip,
            Some(likes_label),
            &9u16.to_le_bytes(),
        )
        .unwrap();

    // Provide the inline-property-bytes profile projection explicitly so the test does not race
    // against other parallel tests that mutate the process-global test label registry.
    let a_label_id = crate::test_labels::vertex_label_id_for_name("UnionPayloadFusionA");
    let execution = GqlExecutionContext {
        resolved_labels: Some(
            gleaph_graph_kernel::name_index::LabelIndex::try_from(ResolvedLabelTable {
                vertex: vec![ResolvedVertexLabel {
                    name: "UnionPayloadFusionA".to_string(),
                    id: a_label_id,
                }],
                edge: vec![
                    ResolvedEdgeLabel::with_inline_property(
                        "UnionPayloadFusionKnows".to_string(),
                        knows_label,
                        profile.clone(),
                        None,
                    ),
                    ResolvedEdgeLabel::with_inline_property(
                        "UnionPayloadFusionLikes".to_string(),
                        likes_label,
                        profile,
                        None,
                    ),
                ],
            })
            .expect("labels"),
        ),
        ..GqlExecutionContext::with_host_test_element_id_key()
    };

    let label_expr = LabelExpr::Or(
        Box::new(LabelExpr::Name("UnionPayloadFusionKnows".into())),
        Box::new(LabelExpr::Name("UnionPayloadFusionLikes".into())),
    );
    let plan = plan(vec![
        PlanOp::NodeScan {
            variable: "a".into(),
            label: Some("UnionPayloadFusionA".into()),
            property_projection: None,
        },
        PlanOp::Expand {
            ordered_by: None,
            src: "a".into(),
            edge: "e".into(),
            dst: "b".into(),
            direction: EdgeDirection::PointingRight,
            label: None,
            label_expr: Some(label_expr),
            var_len: None,
            indexed_edge_equality: None,
            edge_inline_property_predicate: Some(EdgeInlinePropertyPredicate {
                op: CmpOp::Eq,
                value: ScanValue::Literal(Value::Int64(7)),
            }),
            edge_inline_vector_predicate: None,
            edge_property_projection: Some(Arc::from([Str::from("distance")])),
            dst_property_projection: None,
            hop_aux_binding: None,
            emit_edge_binding: true,
            near_group_var: None,
            far_group_var: None,
            path_var: None,
            emit_path_binding: false,
        },
        PlanOp::Project {
            columns: vec![project(var("b"), "b")],
            distinct: false,
        },
    ]);

    let result = store
        .execute_plan_query(&plan, &params(), execution)
        .expect("execute union label_expr inline property fusion");

    assert_eq!(result.rows.len(), 2);
}

#[test]
fn wildcard_label_expr_edge_inline_property_predicate_fuses_via_catalog_fallback() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let a = store
        .insert_vertex_named(["WcPayloadA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let match_b = store
        .insert_vertex_named(["WcPayloadB"], Vec::<(&str, Value)>::new())
        .expect("match");
    let skip_b = store
        .insert_vertex_named(["WcPayloadB"], Vec::<(&str, Value)>::new())
        .expect("skip");
    let road = crate::test_labels::edge_label_id_for_name("WcPayloadRoad");
    let alt = crate::test_labels::edge_label_id_for_name("WcPayloadAlt");
    for label_id in [road, alt] {
        crate::test_labels::install_test_edge_inline_property_profile(
            label_id,
            EdgeInlinePropertyProfile {
                byte_width: 2,
                encoding: EdgeInlinePropertyEncoding::RawU16,
            },
        );
    }
    store
        .insert_directed_edge_with_inline_property_bytes(
            a,
            match_b,
            Some(road),
            &5u16.to_le_bytes(),
        )
        .unwrap();
    store
        .insert_directed_edge_with_inline_property_bytes(a, skip_b, Some(alt), &9u16.to_le_bytes())
        .unwrap();

    let plan = plan(vec![
        PlanOp::NodeScan {
            variable: "a".into(),
            label: Some("WcPayloadA".into()),
            property_projection: None,
        },
        PlanOp::Expand {
            ordered_by: None,
            src: "a".into(),
            edge: "e".into(),
            dst: "b".into(),
            direction: EdgeDirection::PointingRight,
            label: None,
            label_expr: Some(LabelExpr::Wildcard),
            var_len: None,
            indexed_edge_equality: None,
            edge_inline_property_predicate: Some(EdgeInlinePropertyPredicate {
                op: CmpOp::Eq,
                value: ScanValue::Literal(Value::Int64(5)),
            }),
            edge_inline_vector_predicate: None,
            edge_property_projection: None,
            dst_property_projection: None,
            hop_aux_binding: None,
            emit_edge_binding: true,
            near_group_var: None,
            far_group_var: None,
            path_var: None,
            emit_path_binding: false,
        },
        PlanOp::Project {
            columns: vec![project(var("b"), "b")],
            distinct: false,
        },
    ]);
    let profile = EdgeInlinePropertyProfile {
        byte_width: 2,
        encoding: EdgeInlinePropertyEncoding::RawU16,
    };
    let resolved_labels = ResolvedLabelTable {
        vertex: vec![ResolvedVertexLabel {
            name: "WcPayloadA".into(),
            id: crate::test_labels::vertex_label_id_for_name("WcPayloadA"),
        }],
        edge: vec![
            gleaph_graph_kernel::plan_exec::ResolvedEdgeLabel::new(
                "WcPayloadRoad",
                road,
                profile.clone(),
            ),
            gleaph_graph_kernel::plan_exec::ResolvedEdgeLabel::new("WcPayloadAlt", alt, profile),
        ],
    };
    let result = store
        .execute_plan_query(
            &plan,
            &params(),
            GqlExecutionContext {
                resolved_labels: Some(
                    gleaph_graph_kernel::name_index::LabelIndex::try_from(resolved_labels)
                        .expect("labels"),
                ),
                ..Default::default()
            },
        )
        .expect("wildcard inline property fusion");

    assert_eq!(result.rows.len(), 1);
}

#[test]
fn not_label_expr_edge_inline_property_predicate_fuses_via_catalog_fallback() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let a = store
        .insert_vertex_named(["NotPayloadA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let road_target = store
        .insert_vertex_named(["NotPayloadB"], Vec::<(&str, Value)>::new())
        .expect("road");
    let alt_target = store
        .insert_vertex_named(["NotPayloadB"], Vec::<(&str, Value)>::new())
        .expect("alt");
    let road = crate::test_labels::edge_label_id_for_name("NotPayloadRoad");
    let alt = crate::test_labels::edge_label_id_for_name("NotPayloadAlt");
    for label_id in [road, alt] {
        crate::test_labels::install_test_edge_inline_property_profile(
            label_id,
            EdgeInlinePropertyProfile {
                byte_width: 2,
                encoding: EdgeInlinePropertyEncoding::RawU16,
            },
        );
    }
    store
        .insert_directed_edge_with_inline_property_bytes(
            a,
            road_target,
            Some(road),
            &5u16.to_le_bytes(),
        )
        .unwrap();
    store
        .insert_directed_edge_with_inline_property_bytes(
            a,
            alt_target,
            Some(alt),
            &5u16.to_le_bytes(),
        )
        .unwrap();

    let plan = plan(vec![
        PlanOp::NodeScan {
            variable: "a".into(),
            label: Some("NotPayloadA".into()),
            property_projection: None,
        },
        PlanOp::Expand {
            ordered_by: None,
            src: "a".into(),
            edge: "e".into(),
            dst: "b".into(),
            direction: EdgeDirection::PointingRight,
            label: None,
            label_expr: Some(LabelExpr::Not(Box::new(LabelExpr::Name(
                "NotPayloadRoad".into(),
            )))),
            var_len: None,
            indexed_edge_equality: None,
            edge_inline_property_predicate: Some(EdgeInlinePropertyPredicate {
                op: CmpOp::Eq,
                value: ScanValue::Literal(Value::Int64(5)),
            }),
            edge_inline_vector_predicate: None,
            edge_property_projection: None,
            dst_property_projection: None,
            hop_aux_binding: None,
            emit_edge_binding: true,
            near_group_var: None,
            far_group_var: None,
            path_var: None,
            emit_path_binding: false,
        },
        PlanOp::Project {
            columns: vec![project(var("b"), "b")],
            distinct: false,
        },
    ]);
    let profile = EdgeInlinePropertyProfile {
        byte_width: 2,
        encoding: EdgeInlinePropertyEncoding::RawU16,
    };
    let resolved_labels = ResolvedLabelTable {
        vertex: vec![ResolvedVertexLabel {
            name: "NotPayloadA".into(),
            id: crate::test_labels::vertex_label_id_for_name("NotPayloadA"),
        }],
        edge: vec![
            gleaph_graph_kernel::plan_exec::ResolvedEdgeLabel::new(
                "NotPayloadRoad",
                road,
                profile.clone(),
            ),
            gleaph_graph_kernel::plan_exec::ResolvedEdgeLabel::new("NotPayloadAlt", alt, profile),
        ],
    };
    let result = store
        .execute_plan_query(
            &plan,
            &params(),
            GqlExecutionContext {
                resolved_labels: Some(
                    gleaph_graph_kernel::name_index::LabelIndex::try_from(resolved_labels)
                        .expect("labels"),
                ),
                ..Default::default()
            },
        )
        .expect("not label_expr inline property fusion");

    assert_eq!(result.rows.len(), 1);
    assert!(matches!(result.rows[0].get("b"), Some(Value::Record(_))));
}

#[test]
fn executes_planner_var_len_expand() {
    let store = GraphStore::new();
    let a = store
        .insert_vertex_named(["VarLenSource"], Vec::<(&str, Value)>::new())
        .expect("insert a");
    let b = store
        .insert_vertex_named(["VarLenMid"], Vec::<(&str, Value)>::new())
        .expect("insert b");
    let c = store
        .insert_vertex_named(["VarLenTarget"], Vec::<(&str, Value)>::new())
        .expect("insert c");
    store
        .insert_directed_edge_named(a, b, Some("VarLenRel"), Vec::<(&str, Value)>::new())
        .expect("a->b");
    store
        .insert_directed_edge_named(b, c, Some("VarLenRel"), Vec::<(&str, Value)>::new())
        .expect("b->c");
    store
        .insert_directed_edge_named(a, c, Some("VarLenRel"), Vec::<(&str, Value)>::new())
        .expect("a->c");

    let one_hop = plan_gql("MATCH (a:VarLenSource)-[:VarLenRel]->{1,1}(x) RETURN x");
    let one_hop_rows = store
        .execute_plan_query(&one_hop, &params(), GqlExecutionContext::default())
        .expect("one hop expand")
        .rows;
    assert_eq!(one_hop_rows.len(), 2);

    let two_hop = plan_gql("MATCH (a:VarLenSource)-[:VarLenRel]->{2,2}(x) RETURN x");
    let two_hop_rows = store
        .execute_plan_query(&two_hop, &params(), GqlExecutionContext::default())
        .expect("two hop expand")
        .rows;
    assert_eq!(two_hop_rows.len(), 1);
}

#[test]
fn var_len_edge_property_projection_returns_projected_properties() {
    let store = GraphStore::new();
    let a = store
        .insert_vertex_named(["VarLenProjA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b = store
        .insert_vertex_named(["VarLenProjMid"], Vec::<(&str, Value)>::new())
        .expect("b");
    let c = store
        .insert_vertex_named(["VarLenProjC"], Vec::<(&str, Value)>::new())
        .expect("c");
    // Use the same property value on both hops: reverse-in edge aliases on the
    // intermediate vertex can share canonical property storage with the next forward edge.
    store
        .insert_directed_edge_named(a, b, Some("VarLenProjRel"), [("since", Value::Int64(5))])
        .expect("a->b");
    store
        .insert_directed_edge_named(b, c, Some("VarLenProjRel"), [("since", Value::Int64(5))])
        .expect("b->c");

    let gql_plan = plan_gql(
        "MATCH (a:VarLenProjA)-[e:VarLenProjRel]->{2,2}(c:VarLenProjC) \
         RETURN e.since AS sinces",
    );
    let edge_projection = gql_plan.ops().iter().find_map(|op| match op {
        PlanOp::Expand {
            var_len,
            edge_property_projection,
            ..
        }
        | PlanOp::ExpandFilter {
            var_len,
            edge_property_projection,
            ..
        } if var_len.is_some() => edge_property_projection.clone(),
        _ => None,
    });
    assert_eq!(
        edge_projection.as_ref().map(|rc| {
            rc.iter()
                .map(|s| s.as_ref().to_string())
                .collect::<Vec<_>>()
        }),
        Some(vec!["since".to_string()]),
        "planner should infer edge property projection for RETURN e.since: {:?}",
        gql_plan.ops()
    );

    let result = store
        .execute_plan_query(&gql_plan, &params(), GqlExecutionContext::default())
        .expect("var_len edge property projection");

    assert_eq!(result.rows.len(), 1);
    assert_eq!(
        result.rows[0].get("sinces"),
        Some(&Value::List(vec![Value::Int64(5), Value::Int64(5)]))
    );
}

#[test]
fn expand_hop_aux_binding_returns_edge_inline_property_bytes() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let a = store
        .insert_vertex_named(["HopAuxA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b = store
        .insert_vertex_named(["HopAuxB"], Vec::<(&str, Value)>::new())
        .expect("b");
    let label_id = crate::test_labels::edge_label_id_for_name("HopAuxRoad");
    crate::test_labels::install_test_edge_inline_property_profile(
        label_id,
        EdgeInlinePropertyProfile {
            byte_width: 2,
            encoding: EdgeInlinePropertyEncoding::RawU16,
        },
    );
    let inline_property_bytes = 7u16.to_le_bytes();
    store
        .insert_directed_edge_with_inline_property_bytes(
            a,
            b,
            Some(label_id),
            &inline_property_bytes,
        )
        .unwrap();

    let plan = plan_gql("MATCH (a:HopAuxA)-[e:HopAuxRoad]->(b:HopAuxB) RETURN e__hop_aux AS aux");
    let hop_aux_binding = plan.ops().iter().find_map(|op| match op {
        PlanOp::Expand {
            hop_aux_binding, ..
        }
        | PlanOp::ExpandFilter {
            hop_aux_binding, ..
        } => hop_aux_binding.clone(),
        _ => None,
    });
    assert_eq!(hop_aux_binding.as_deref(), Some("e__hop_aux"));

    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("hop_aux expand");

    assert_eq!(result.rows.len(), 1);
    assert_eq!(
        result.rows[0].get("aux"),
        Some(&Value::Bytes(inline_property_bytes.to_vec()))
    );
}

#[test]
fn var_len_hop_aux_binding_returns_inline_property_bytes_list() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let a = store
        .insert_vertex_named(["HopAuxVarA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b = store
        .insert_vertex_named(["HopAuxVarMid"], Vec::<(&str, Value)>::new())
        .expect("b");
    let c = store
        .insert_vertex_named(["HopAuxVarC"], Vec::<(&str, Value)>::new())
        .expect("c");
    let label_id = crate::test_labels::edge_label_id_for_name("HopAuxVarRoad");
    crate::test_labels::install_test_edge_inline_property_profile(
        label_id,
        EdgeInlinePropertyProfile {
            byte_width: 2,
            encoding: EdgeInlinePropertyEncoding::RawU16,
        },
    );
    let hop1 = 3u16.to_le_bytes();
    let hop2 = 7u16.to_le_bytes();
    store
        .insert_directed_edge_with_inline_property_bytes(a, b, Some(label_id), &hop1)
        .unwrap();
    store
        .insert_directed_edge_with_inline_property_bytes(b, c, Some(label_id), &hop2)
        .unwrap();

    let plan = plan_gql(
        "MATCH (a:HopAuxVarA)-[e:HopAuxVarRoad]->{2,2}(c:HopAuxVarC) RETURN e__hop_aux AS aux",
    );
    let hop_aux_binding = plan.ops().iter().find_map(|op| match op {
        PlanOp::Expand {
            var_len,
            hop_aux_binding,
            ..
        }
        | PlanOp::ExpandFilter {
            var_len,
            hop_aux_binding,
            ..
        } if var_len.is_some() => hop_aux_binding.clone(),
        _ => None,
    });
    assert_eq!(hop_aux_binding.as_deref(), Some("e__hop_aux"));

    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("var_len hop_aux");

    assert_eq!(result.rows.len(), 1);
    assert_eq!(
        result.rows[0].get("aux"),
        Some(&Value::List(vec![
            Value::Bytes(hop1.to_vec()),
            Value::Bytes(hop2.to_vec()),
        ]))
    );
}

#[test]
fn executes_planner_expand_filter() {
    let store = GraphStore::new();
    let a = store
        .insert_vertex_named(
            ["PlannerQueryExpandFilterSource"],
            [("name", Value::Text("Planner EF A".into()))],
        )
        .expect("insert source");
    let keep = store
        .insert_vertex_named(
            ["PlannerQueryExpandFilterTarget"],
            [
                ("name", Value::Text("Planner EF Keep".into())),
                ("age", Value::Int64(30)),
            ],
        )
        .expect("insert keep target");
    let drop = store
        .insert_vertex_named(
            ["PlannerQueryExpandFilterTarget"],
            [
                ("name", Value::Text("Planner EF Drop".into())),
                ("age", Value::Int64(12)),
            ],
        )
        .expect("insert drop target");
    store
        .insert_directed_edge_named(
            a,
            keep,
            Some("PlannerQueryExpandFilterRel"),
            Vec::<(&str, Value)>::new(),
        )
        .expect("insert keep edge");
    store
        .insert_directed_edge_named(
            a,
            drop,
            Some("PlannerQueryExpandFilterRel"),
            Vec::<(&str, Value)>::new(),
        )
        .expect("insert drop edge");
    let plan = plan_gql(
        "MATCH (a:PlannerQueryExpandFilterSource)-[e:PlannerQueryExpandFilterRel]->\
             (b:PlannerQueryExpandFilterTarget) WHERE b.age > 18 \
             RETURN a.name AS a_name, b.name AS b_name",
    );
    assert!(
        plan.ops()
            .iter()
            .any(|op| matches!(op, PlanOp::ExpandFilter { .. }))
    );

    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("execute planned query");

    assert_eq!(result.rows.len(), 1);
    assert_eq!(
        result.rows[0].get("b_name"),
        Some(&Value::Text("Planner EF Keep".into()))
    );
}

#[test]
fn directed_expand_projects_endpoint_and_edge_properties() {
    let store = GraphStore::new();
    let a = store
        .insert_vertex_named(
            ["QueryExpandSource"],
            [("name", Value::Text("Expand Alice".into()))],
        )
        .expect("insert source");
    let b = store
        .insert_vertex_named(
            ["QueryExpandTarget"],
            [("name", Value::Text("Expand Bob".into()))],
        )
        .expect("insert target");
    store
        .insert_directed_edge_named(a, b, Some("QueryKnows"), [("since", Value::Int64(2026))])
        .expect("insert edge");
    let plan = plan(vec![
        PlanOp::NodeScan {
            variable: "a".into(),
            label: Some("QueryExpandSource".into()),
            property_projection: None,
        },
        PlanOp::Expand {
            ordered_by: None,
            src: "a".into(),
            edge: "e".into(),
            dst: "b".into(),
            direction: EdgeDirection::PointingRight,
            label: Some("QueryKnows".into()),
            label_expr: None,
            var_len: None,
            indexed_edge_equality: None,
            edge_inline_property_predicate: None,
            edge_inline_vector_predicate: None,
            edge_property_projection: None,
            dst_property_projection: None,
            hop_aux_binding: None,
            emit_edge_binding: true,
            near_group_var: None,
            far_group_var: None,
            path_var: None,
            emit_path_binding: false,
        },
        PlanOp::Project {
            columns: vec![
                project(prop("a", "name"), "a_name"),
                project(prop("b", "name"), "b_name"),
                project(prop("e", "since"), "since"),
            ],
            distinct: false,
        },
    ]);

    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("execute query");

    assert_eq!(result.rows.len(), 1);
    assert_eq!(
        result.rows[0].get("a_name"),
        Some(&Value::Text("Expand Alice".into()))
    );
    assert_eq!(
        result.rows[0].get("b_name"),
        Some(&Value::Text("Expand Bob".into()))
    );
    assert_eq!(result.rows[0].get("since"), Some(&Value::Int64(2026)));
}

#[test]
fn reverse_expand_resolves_edge_properties_through_alias() {
    let store = GraphStore::new();
    let a = store
        .insert_vertex_named(["QueryReverseSource"], [("name", Value::Text("A".into()))])
        .expect("insert source");
    let b = store
        .insert_vertex_named(["QueryReverseTarget"], [("name", Value::Text("B".into()))])
        .expect("insert target");
    store
        .insert_directed_edge_named(
            a,
            b,
            Some("QueryReverseKnows"),
            [("since", Value::Int64(2027))],
        )
        .expect("insert edge");

    let plan = plan(vec![
        PlanOp::NodeScan {
            variable: "b".into(),
            label: Some("QueryReverseTarget".into()),
            property_projection: None,
        },
        PlanOp::Expand {
            ordered_by: None,
            src: "b".into(),
            edge: "e".into(),
            dst: "a".into(),
            direction: EdgeDirection::PointingLeft,
            label: Some("QueryReverseKnows".into()),
            label_expr: None,
            var_len: None,
            indexed_edge_equality: None,
            edge_inline_property_predicate: None,
            edge_inline_vector_predicate: None,
            edge_property_projection: None,
            dst_property_projection: None,
            hop_aux_binding: None,
            emit_edge_binding: true,
            near_group_var: None,
            far_group_var: None,
            path_var: None,
            emit_path_binding: false,
        },
        PlanOp::Project {
            columns: vec![project(prop("e", "since"), "since")],
            distinct: false,
        },
    ]);

    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("execute reverse query");

    assert_eq!(result.rows.len(), 1);
    assert_eq!(result.rows[0].get("since"), Some(&Value::Int64(2027)));
}

#[test]
fn undirected_expand_from_noncanonical_endpoint_resolves_edge_properties_through_alias() {
    let store = GraphStore::new();
    let low = store
        .insert_vertex_named(["QueryUndirLow"], [("name", Value::Text("low".into()))])
        .expect("insert low");
    let high = store
        .insert_vertex_named(["QueryUndirHigh"], [("name", Value::Text("high".into()))])
        .expect("insert high");
    store
        .insert_undirected_edge_named(
            low,
            high,
            Some("QueryUndirKnows"),
            [("since", Value::Int64(2028))],
        )
        .expect("insert edge");

    let plan = plan(vec![
        PlanOp::NodeScan {
            variable: "a".into(),
            label: Some("QueryUndirLow".into()),
            property_projection: None,
        },
        PlanOp::Expand {
            ordered_by: None,
            src: "a".into(),
            edge: "e".into(),
            dst: "b".into(),
            direction: EdgeDirection::Undirected,
            label: Some("QueryUndirKnows".into()),
            label_expr: None,
            var_len: None,
            indexed_edge_equality: None,
            edge_inline_property_predicate: None,
            edge_inline_vector_predicate: None,
            edge_property_projection: None,
            dst_property_projection: None,
            hop_aux_binding: None,
            emit_edge_binding: true,
            near_group_var: None,
            far_group_var: None,
            path_var: None,
            emit_path_binding: false,
        },
        PlanOp::Project {
            columns: vec![project(prop("e", "since"), "since")],
            distinct: false,
        },
    ]);

    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("execute undirected query");

    assert_eq!(result.rows.len(), 1);
    assert_eq!(result.rows[0].get("since"), Some(&Value::Int64(2028)));
}

fn setup_reused_dst_expand_graph(store: &GraphStore) -> VertexId {
    let a = store
        .insert_vertex_named(["ReuseExpandA"], [("name", Value::Text("anchor".into()))])
        .expect("insert anchor");
    let b = store
        .insert_vertex_named(["ReuseExpandB"], [("name", Value::Text("other".into()))])
        .expect("insert neighbor");
    store
        .insert_directed_edge_named(a, a, Some("ReuseExpandRel"), Vec::<(&str, Value)>::new())
        .expect("self-loop");
    store
        .insert_directed_edge_named(a, b, Some("ReuseExpandRel"), Vec::<(&str, Value)>::new())
        .expect("out-edge");
    a
}

#[test]
fn expand_reused_dst_only_keeps_self_loop_edges() {
    let store = GraphStore::new();
    let anchor = setup_reused_dst_expand_graph(&store);
    let plan =
        plan_gql("MATCH (a:ReuseExpandA)-[:ReuseExpandRel]->(a) RETURN ELEMENT_ID(a) AS a_id");
    let result = store
        .execute_plan_query(
            &plan,
            &params(),
            GqlExecutionContext::with_host_test_element_id_key(),
        )
        .expect("reused dst expand");
    assert_eq!(
        result.rows.len(),
        1,
        "only self-loop may satisfy reused dst: {:?}",
        result.rows
    );
    let Value::Bytes(id_bytes) = result.rows[0].get("a_id").expect("a_id column") else {
        panic!(
            "expected ELEMENT_ID bytes, got {:?}",
            result.rows[0].get("a_id")
        );
    };
    assert_eq!(
        GraphPathVertexId::try_from_slice(id_bytes.as_ref())
            .expect("decode vertex id")
            .decode_global(&ElementIdEncodingKey::host_test_fixture()),
        store.global_vertex_id(anchor).expect("anchor global id"),
    );
}

#[test]
fn expand_reused_dst_rejects_neighbor_mismatch() {
    let store = GraphStore::new();
    setup_reused_dst_expand_graph(&store);
    let plan = plan_gql("MATCH (a:ReuseExpandA)-[:ReuseExpandRel]->(a) RETURN a.name AS name");
    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("reused dst expand");
    assert!(
        !result
            .rows
            .iter()
            .any(|row| row.get("name") == Some(&Value::Text("other".into()))),
        "reused dst must not adopt neighbor vertex binding: {:?}",
        result.rows
    );
}

#[test]
fn limited_expand_reused_dst_skips_neighbor_mismatch() {
    let store = GraphStore::new();
    setup_reused_dst_expand_graph(&store);
    let plan =
        plan_gql("MATCH (a:ReuseExpandA)-[:ReuseExpandRel]->(a) RETURN a.name AS name LIMIT 1");
    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("reused dst expand");
    assert_eq!(text_column(&result, "name"), vec!["anchor"]);
}

fn setup_reused_dst_relabeled_graph(store: &GraphStore) -> VertexId {
    let a = store
        .insert_vertex_named(
            ["ReuseRelabelPerson", "ReuseRelabelUser"],
            [("name", Value::Text("anchor".into()))],
        )
        .expect("insert anchor");
    let b = store
        .insert_vertex_named(
            ["ReuseRelabelPerson"],
            [("name", Value::Text("other".into()))],
        )
        .expect("insert neighbor");
    store
        .insert_directed_edge_named(a, a, Some("ReuseRelabelRel"), Vec::<(&str, Value)>::new())
        .expect("self-loop");
    store
        .insert_directed_edge_named(a, b, Some("ReuseRelabelRel"), Vec::<(&str, Value)>::new())
        .expect("out-edge");
    a
}

#[test]
fn expand_reused_dst_relabeled_endpoints_keep_self_loop() {
    let store = GraphStore::new();
    let anchor = setup_reused_dst_relabeled_graph(&store);
    let plan = plan_gql(
        "MATCH (a:ReuseRelabelPerson)-[:ReuseRelabelRel]->(a:ReuseRelabelUser) RETURN ELEMENT_ID(a) AS a_id",
    );
    let result = store
        .execute_plan_query(
            &plan,
            &params(),
            GqlExecutionContext::with_host_test_element_id_key(),
        )
        .expect("reused relabeled dst expand");
    assert_eq!(
        result.rows.len(),
        1,
        "self-loop with relabeled reuse must keep anchor: {:?}",
        result.rows
    );
    let Value::Bytes(id_bytes) = result.rows[0].get("a_id").expect("a_id column") else {
        panic!(
            "expected ELEMENT_ID bytes, got {:?}",
            result.rows[0].get("a_id")
        );
    };
    assert_eq!(
        GraphPathVertexId::try_from_slice(id_bytes.as_ref())
            .expect("decode vertex id")
            .decode_global(&ElementIdEncodingKey::host_test_fixture()),
        store.global_vertex_id(anchor).expect("anchor global id"),
    );
}

#[test]
fn expand_filter_applies_destination_predicate() {
    let store = GraphStore::new();
    let a = store
        .insert_vertex_named(["QueryExpandFilterSource"], Vec::<(&str, Value)>::new())
        .expect("insert source");
    let keep = store
        .insert_vertex_named(["QueryExpandFilterTarget"], [("age", Value::Int64(44))])
        .expect("insert keep target");
    let drop = store
        .insert_vertex_named(["QueryExpandFilterTarget"], [("age", Value::Int64(10))])
        .expect("insert drop target");
    store
        .insert_directed_edge_named(
            a,
            keep,
            Some("QueryExpandFilterEdge"),
            Vec::<(&str, Value)>::new(),
        )
        .expect("insert keep edge");
    store
        .insert_directed_edge_named(
            a,
            drop,
            Some("QueryExpandFilterEdge"),
            Vec::<(&str, Value)>::new(),
        )
        .expect("insert drop edge");
    let plan = plan(vec![
        PlanOp::NodeScan {
            variable: "a".into(),
            label: Some("QueryExpandFilterSource".into()),
            property_projection: None,
        },
        PlanOp::ExpandFilter {
            ordered_by: None,
            src: "a".into(),
            edge: "e".into(),
            dst: "b".into(),
            direction: EdgeDirection::PointingRight,
            label: Some("QueryExpandFilterEdge".into()),
            label_expr: None,
            var_len: None,
            indexed_edge_equality: None,
            edge_inline_property_predicate: None,
            edge_inline_vector_predicate: None,
            dst_filter: vec![Expr::new(ExprKind::Compare {
                left: Box::new(prop("b", "age")),
                op: CmpOp::Gt,
                right: Box::new(Expr::new(ExprKind::Literal(Value::Int64(18)))),
            })],
            edge_property_projection: None,
            dst_property_projection: None,
            hop_aux_binding: None,
            emit_edge_binding: true,
            near_group_var: None,
            far_group_var: None,
            path_var: None,
            emit_path_binding: false,
        },
        PlanOp::Project {
            columns: vec![project(prop("b", "age"), "age")],
            distinct: false,
        },
    ]);

    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("execute query");

    assert_eq!(result.rows.len(), 1);
    assert_eq!(result.rows[0].get("age"), Some(&Value::Int64(44)));
}

#[test]
fn expand_indexed_edge_equality_filters_candidates() {
    let store = GraphStore::new();
    let _weight_index = crate::test_labels::enter_indexed_edge_property_named("weight");
    let a = store
        .insert_vertex_named(["IdxEqA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b_match = store
        .insert_vertex_named(["IdxEqB"], Vec::<(&str, Value)>::new())
        .expect("b match");
    let b_miss = store
        .insert_vertex_named(["IdxEqB"], Vec::<(&str, Value)>::new())
        .expect("b miss");
    store
        .insert_directed_edge_named(a, b_match, Some("IdxEqRel"), [("weight", Value::Int64(5))])
        .expect("match edge");
    store
        .insert_directed_edge_named(a, b_miss, Some("IdxEqRel"), [("weight", Value::Int64(9))])
        .expect("miss edge");
    let plan = plan(vec![
        PlanOp::NodeScan {
            variable: "a".into(),
            label: Some("IdxEqA".into()),
            property_projection: None,
        },
        PlanOp::Expand {
            ordered_by: None,
            src: "a".into(),
            edge: "e".into(),
            dst: "b".into(),
            direction: EdgeDirection::PointingRight,
            label: Some("IdxEqRel".into()),
            label_expr: None,
            var_len: None,
            indexed_edge_equality: Some(("weight".into(), ScanValue::Literal(Value::Int64(5)))),
            edge_inline_property_predicate: None,
            edge_inline_vector_predicate: None,
            edge_property_projection: None,
            dst_property_projection: None,
            hop_aux_binding: None,
            emit_edge_binding: true,
            near_group_var: None,
            far_group_var: None,
            path_var: None,
            emit_path_binding: false,
        },
        PlanOp::Project {
            columns: vec![project(var("b"), "b")],
            distinct: false,
        },
    ]);
    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("indexed expand");
    assert_eq!(result.rows.len(), 1);
}

#[test]
fn indexed_edge_equality_expand_return_inline_property() {
    let store = GraphStore::new();
    let _weight_index = crate::test_labels::enter_indexed_edge_property_named("weight");
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let a = store
        .insert_vertex_named(["IdxEqWgtA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b_match = store
        .insert_vertex_named(["IdxEqWgtB"], Vec::<(&str, Value)>::new())
        .expect("b match");
    let b_miss = store
        .insert_vertex_named(["IdxEqWgtB"], Vec::<(&str, Value)>::new())
        .expect("b miss");
    let label_id = crate::test_labels::edge_label_id_for_name("IdxEqWgtRel");
    crate::test_labels::install_test_edge_inline_property_profile(
        label_id,
        EdgeInlinePropertyProfile {
            byte_width: 2,
            encoding: EdgeInlinePropertyEncoding::RawU16,
        },
    );
    let weight_prop = crate::test_labels::property_id_for_name("weight");
    let match_edge = store
        .insert_directed_edge_with_inline_property_bytes(
            a,
            b_match,
            Some(label_id),
            &5u16.to_le_bytes(),
        )
        .expect("match edge");
    store
        .set_edge_property(
            match_edge.occurrence(EdgeOrientation::Forward),
            weight_prop,
            Value::Int64(5),
        )
        .expect("match edge property");
    let miss_edge = store
        .insert_directed_edge_with_inline_property_bytes(
            a,
            b_miss,
            Some(label_id),
            &9u16.to_le_bytes(),
        )
        .expect("miss edge");
    store
        .set_edge_property(
            miss_edge.occurrence(EdgeOrientation::Forward),
            weight_prop,
            Value::Int64(9),
        )
        .expect("miss edge property");

    let inline_property = prop("e", "distance");
    let plan = plan(vec![
        PlanOp::NodeScan {
            variable: "a".into(),
            label: Some("IdxEqWgtA".into()),
            property_projection: None,
        },
        PlanOp::Expand {
            ordered_by: None,
            src: "a".into(),
            edge: "e".into(),
            dst: "b".into(),
            direction: EdgeDirection::PointingRight,
            label: Some("IdxEqWgtRel".into()),
            label_expr: None,
            var_len: None,
            indexed_edge_equality: Some(("weight".into(), ScanValue::Literal(Value::Int64(5)))),
            edge_inline_property_predicate: None,
            edge_inline_vector_predicate: None,
            edge_property_projection: None,
            dst_property_projection: None,
            hop_aux_binding: None,
            emit_edge_binding: true,
            near_group_var: None,
            far_group_var: None,
            path_var: None,
            emit_path_binding: false,
        },
        PlanOp::Project {
            columns: vec![project(inline_property, "w")],
            distinct: false,
        },
    ]);
    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("indexed expand with gleaph weight return");

    assert_eq!(result.rows.len(), 1);
    assert_eq!(result.rows[0].get("w"), Some(&Value::Uint16(5)));
}

#[test]
fn expand_applies_dst_property_projection_for_property_return() {
    let store = GraphStore::new();
    let a = store
        .insert_vertex_named(["ProjA"], [("uid", Value::Text("a1".into()))])
        .expect("a");
    let b = store
        .insert_vertex_named(["ProjB"], [("uid", Value::Text("b1".into()))])
        .expect("b");
    store
        .insert_directed_edge_named(a, b, Some("ProjRel"), Vec::<(&str, Value)>::new())
        .expect("edge");
    let plan = plan(vec![
        PlanOp::NodeScan {
            variable: "a".into(),
            label: Some("ProjA".into()),
            property_projection: None,
        },
        PlanOp::Expand {
            ordered_by: None,
            src: "a".into(),
            edge: "e".into(),
            dst: "b".into(),
            direction: EdgeDirection::PointingRight,
            label: Some("ProjRel".into()),
            label_expr: None,
            var_len: None,
            indexed_edge_equality: None,
            edge_inline_property_predicate: None,
            edge_inline_vector_predicate: None,
            edge_property_projection: Some(Arc::from([])),
            dst_property_projection: Some(Arc::from([Str::from("uid")])),
            hop_aux_binding: None,
            emit_edge_binding: false,
            near_group_var: None,
            far_group_var: None,
            path_var: None,
            emit_path_binding: false,
        },
        PlanOp::Project {
            columns: vec![
                project(prop("a", "uid"), "a_uid"),
                project(prop("b", "uid"), "b_uid"),
            ],
            distinct: false,
        },
    ]);
    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("projection expand");
    assert_eq!(result.rows.len(), 1);
    assert_eq!(result.rows[0].get("a_uid"), Some(&Value::Text("a1".into())));
    assert_eq!(result.rows[0].get("b_uid"), Some(&Value::Text("b1".into())));
}

#[test]
fn return_star_projects_vertex_and_edge_records() {
    let store = GraphStore::new();
    let a = store
        .insert_vertex_named(
            ["QueryReturnStarSource"],
            [("name", Value::Text("Star A".into()))],
        )
        .expect("insert source");
    let b = store
        .insert_vertex_named(
            ["QueryReturnStarTarget"],
            [("name", Value::Text("Star B".into()))],
        )
        .expect("insert target");
    store
        .insert_directed_edge_named(
            a,
            b,
            Some("QueryReturnStarEdge"),
            [("since", Value::Int64(1))],
        )
        .expect("insert edge");
    let plan = plan(vec![
        PlanOp::NodeScan {
            variable: "a".into(),
            label: Some("QueryReturnStarSource".into()),
            property_projection: None,
        },
        PlanOp::Expand {
            ordered_by: None,
            src: "a".into(),
            edge: "e".into(),
            dst: "b".into(),
            direction: EdgeDirection::PointingRight,
            label: Some("QueryReturnStarEdge".into()),
            label_expr: None,
            var_len: None,
            indexed_edge_equality: None,
            edge_inline_property_predicate: None,
            edge_inline_vector_predicate: None,
            edge_property_projection: None,
            dst_property_projection: None,
            hop_aux_binding: None,
            emit_edge_binding: true,
            near_group_var: None,
            far_group_var: None,
            path_var: None,
            emit_path_binding: false,
        },
        PlanOp::Project {
            columns: vec![],
            distinct: false,
        },
    ]);

    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("execute query");

    assert_eq!(result.rows.len(), 1);
    assert!(matches!(result.rows[0].get("a"), Some(Value::Record(_))));
    assert!(matches!(result.rows[0].get("b"), Some(Value::Record(_))));
    assert!(matches!(result.rows[0].get("e"), Some(Value::Record(_))));
}

#[test]
fn return_abs_inline_property_does_not_break_decoder_prep() {
    let store = GraphStore::new();
    let a = store
        .insert_vertex_named(["AbsWgtA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b = store
        .insert_vertex_named(["AbsWgtB"], Vec::<(&str, Value)>::new())
        .expect("b");
    let label_id = crate::test_labels::edge_label_id_for_name("AbsWgtRoad");
    crate::test_labels::install_test_edge_inline_property_profile(
        label_id,
        gleaph_graph_kernel::entry::EdgeInlinePropertyProfile {
            byte_width: 2,
            encoding: gleaph_graph_kernel::entry::EdgeInlinePropertyEncoding::RawU16,
        },
    );
    store
        .insert_directed_edge_with_inline_property_bytes(a, b, Some(label_id), &3u16.to_le_bytes())
        .expect("edge");
    let gql = "MATCH (a:AbsWgtA)-[e:AbsWgtRoad]->(b:AbsWgtB) RETURN ABS(e.distance) AS w";
    let plan = plan_gql(gql);
    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("abs gleaph weight return");
    assert_eq!(result.rows.len(), 1);
    assert_eq!(result.rows[0].get("w"), Some(&Value::Uint16(3)));
}

#[test]
fn inline_property_accepts_edge_inline_property_profile_without_legacy_weight_profile() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let a = store
        .insert_vertex_named(["PayloadProfileWgtA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b = store
        .insert_vertex_named(["PayloadProfileWgtB"], Vec::<(&str, Value)>::new())
        .expect("b");
    let label_id = crate::test_labels::edge_label_id_for_name("PayloadProfileWgtRoad");
    crate::test_labels::install_test_edge_inline_property_profile(
        label_id,
        EdgeInlinePropertyProfile {
            byte_width: 2,
            encoding: EdgeInlinePropertyEncoding::RawU16,
        },
    );
    store
        .insert_directed_edge_with_inline_property_bytes(a, b, Some(label_id), &[9, 0])
        .expect("edge");

    let gql = "MATCH (a:PayloadProfileWgtA)-[e:PayloadProfileWgtRoad]->(b:PayloadProfileWgtB) RETURN e.distance AS w";
    let plan = plan_gql(gql);
    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("value-profile-only gleaph weight");
    assert_eq!(result.rows[0].get("w"), Some(&Value::Uint16(9)));
}

#[test]
fn gql_union_label_expr_return_inline_property_decodes_per_edge_label() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let a = store
        .insert_vertex_named(["ExpandUnionWgtA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b1 = store
        .insert_vertex_named(["ExpandUnionWgtB"], Vec::<(&str, Value)>::new())
        .expect("b1");
    let b2 = store
        .insert_vertex_named(["ExpandUnionWgtB"], Vec::<(&str, Value)>::new())
        .expect("b2");
    let knows = crate::test_labels::edge_label_id_for_name("ExpandUnionWgtKnows");
    let likes = crate::test_labels::edge_label_id_for_name("ExpandUnionWgtLikes");
    for label_id in [knows, likes] {
        crate::test_labels::install_test_edge_inline_property_profile(
            label_id,
            EdgeInlinePropertyProfile {
                byte_width: 2,
                encoding: EdgeInlinePropertyEncoding::RawU16,
            },
        );
    }
    store
        .insert_directed_edge_with_inline_property_bytes(a, b1, Some(knows), &5u16.to_le_bytes())
        .unwrap();
    store
        .insert_directed_edge_with_inline_property_bytes(a, b2, Some(likes), &9u16.to_le_bytes())
        .unwrap();

    let plan = plan_gql(
        "MATCH (a:ExpandUnionWgtA)-[e:ExpandUnionWgtKnows|ExpandUnionWgtLikes]->(b:ExpandUnionWgtB) \
         RETURN e.distance AS w ORDER BY w",
    );
    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("union label_expr gleaph weight return");

    assert_eq!(result.rows.len(), 2);
    assert_eq!(result.rows[0].get("w"), Some(&Value::Uint16(5)));
    assert_eq!(result.rows[1].get("w"), Some(&Value::Uint16(9)));
}

#[test]
fn gql_union_label_expr_where_inline_property_equality_fuses_and_filters() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let a = store
        .insert_vertex_named(["ExpandUnionWgtEqA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let match_b = store
        .insert_vertex_named(["ExpandUnionWgtEqB"], Vec::<(&str, Value)>::new())
        .expect("match");
    let skip_b = store
        .insert_vertex_named(["ExpandUnionWgtEqB"], Vec::<(&str, Value)>::new())
        .expect("skip");
    let knows = crate::test_labels::edge_label_id_for_name("ExpandUnionWgtEqKnows");
    let likes = crate::test_labels::edge_label_id_for_name("ExpandUnionWgtEqLikes");
    for label_id in [knows, likes] {
        crate::test_labels::install_test_edge_inline_property_profile(
            label_id,
            EdgeInlinePropertyProfile {
                byte_width: 2,
                encoding: EdgeInlinePropertyEncoding::RawU16,
            },
        );
    }
    store
        .insert_directed_edge_with_inline_property_bytes(
            a,
            match_b,
            Some(knows),
            &7u16.to_le_bytes(),
        )
        .unwrap();
    store
        .insert_directed_edge_with_inline_property_bytes(
            a,
            skip_b,
            Some(likes),
            &9u16.to_le_bytes(),
        )
        .unwrap();

    let plan = plan_gql(
        "MATCH (a:ExpandUnionWgtEqA)-[e:ExpandUnionWgtEqKnows|ExpandUnionWgtEqLikes]->(b:ExpandUnionWgtEqB) \
         WHERE e.distance = 7 RETURN b",
    );
    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("union label_expr gleaph weight where");

    assert_eq!(result.rows.len(), 1);
}

#[test]
fn gql_var_len_return_inline_property_list_on_group_edge() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let a = store
        .insert_vertex_named(["VarLenWgtA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b = store
        .insert_vertex_named(["VarLenWgtMid"], Vec::<(&str, Value)>::new())
        .expect("b");
    let c = store
        .insert_vertex_named(["VarLenWgtC"], Vec::<(&str, Value)>::new())
        .expect("c");
    let label_id = crate::test_labels::edge_label_id_for_name("VarLenWgtRoad");
    crate::test_labels::install_test_edge_inline_property_profile(
        label_id,
        EdgeInlinePropertyProfile {
            byte_width: 2,
            encoding: EdgeInlinePropertyEncoding::RawU16,
        },
    );
    store
        .insert_directed_edge_with_inline_property_bytes(a, b, Some(label_id), &3u16.to_le_bytes())
        .unwrap();
    store
        .insert_directed_edge_with_inline_property_bytes(b, c, Some(label_id), &7u16.to_le_bytes())
        .unwrap();

    let plan = plan_gql(
        "MATCH (a:VarLenWgtA)-[e:VarLenWgtRoad]->{2,2}(c:VarLenWgtC) RETURN e.distance AS w",
    );
    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("group edge inline property return");
    assert_eq!(result.rows.len(), 1);
    let expected = Value::List(vec![Value::Uint16(3), Value::Uint16(7)]);
    assert_eq!(result.rows[0].get("w"), Some(&expected));
}

#[cfg(feature = "cypher")]
#[test]
fn gql_var_len_return_inline_property_decodes_indexed_last_hop_edge() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let a = store
        .insert_vertex_named(["VarLenWgtA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b = store
        .insert_vertex_named(["VarLenWgtMid"], Vec::<(&str, Value)>::new())
        .expect("b");
    let c = store
        .insert_vertex_named(["VarLenWgtC"], Vec::<(&str, Value)>::new())
        .expect("c");
    let label_id = crate::test_labels::edge_label_id_for_name("VarLenWgtRoad");
    crate::test_labels::install_test_edge_inline_property_profile(
        label_id,
        EdgeInlinePropertyProfile {
            byte_width: 2,
            encoding: EdgeInlinePropertyEncoding::RawU16,
        },
    );
    store
        .insert_directed_edge_with_inline_property_bytes(a, b, Some(label_id), &3u16.to_le_bytes())
        .unwrap();
    store
        .insert_directed_edge_with_inline_property_bytes(b, c, Some(label_id), &7u16.to_le_bytes())
        .unwrap();

    let plan = plan_gql(
        "MATCH (a:VarLenWgtA)-[e:VarLenWgtRoad]->{2,2}(c:VarLenWgtC) RETURN e[-1].distance AS w",
    );
    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("var_len gleaph weight return");

    assert_eq!(result.rows.len(), 1);
    assert_eq!(result.rows[0].get("w"), Some(&Value::Uint16(7)));
}

#[test]
fn gql_quantified_subpath_binds_node_and_edge_groups() {
    let store = GraphStore::new();
    let a = store
        .insert_vertex_named(["QtyHopA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b = store
        .insert_vertex_named(["QtyHopMid"], Vec::<(&str, Value)>::new())
        .expect("b");
    let c = store
        .insert_vertex_named(["QtyHopC"], Vec::<(&str, Value)>::new())
        .expect("c");
    let dead_end = store
        .insert_vertex_named(["QtyHopDead"], Vec::<(&str, Value)>::new())
        .expect("dead");
    store
        .insert_directed_edge_named(a, b, Some("QtyHopRoad"), Vec::<(&str, Value)>::new())
        .expect("a->b");
    store
        .insert_directed_edge_named(b, c, Some("QtyHopRoad"), Vec::<(&str, Value)>::new())
        .expect("b->c");
    store
        .insert_directed_edge_named(a, dead_end, Some("QtyHopRoad"), Vec::<(&str, Value)>::new())
        .expect("a->dead");

    let plan = plan_gql(
        "MATCH (a:QtyHopA)((u)-[e:QtyHopRoad]->(v)){2,2}(c:QtyHopC) \
         RETURN CARDINALITY(u) AS u_hops, CARDINALITY(v) AS v_hops, CARDINALITY(e) AS e_hops",
    );
    let group_expand = plan.ops().iter().find_map(|op| match op {
        PlanOp::Expand {
            near_group_var,
            far_group_var,
            var_len,
            ..
        } if var_len.is_some() => Some((near_group_var.clone(), far_group_var.clone())),
        _ => None,
    });
    assert_eq!(
        group_expand,
        Some((Some("u".into()), Some("v".into()))),
        "quantified subpath should plan var_len expand with node group vars: {:?}",
        plan.ops()
    );

    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("quantified subpath node groups");

    assert_eq!(result.rows.len(), 1);
    assert_eq!(result.rows[0].get("u_hops"), Some(&Value::Int64(2)));
    assert_eq!(result.rows[0].get("v_hops"), Some(&Value::Int64(2)));
    assert_eq!(result.rows[0].get("e_hops"), Some(&Value::Int64(2)));
}

#[test]
fn gql_var_len_path_var_binds_traversed_path() {
    let store = GraphStore::new();
    let a = store
        .insert_vertex_named(["PathVarA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b = store
        .insert_vertex_named(["PathVarMid"], Vec::<(&str, Value)>::new())
        .expect("b");
    let c = store
        .insert_vertex_named(["PathVarC"], Vec::<(&str, Value)>::new())
        .expect("c");
    store
        .insert_directed_edge_named(a, b, Some("PathVarRoad"), Vec::<(&str, Value)>::new())
        .expect("a->b");
    store
        .insert_directed_edge_named(b, c, Some("PathVarRoad"), Vec::<(&str, Value)>::new())
        .expect("b->c");

    let plan = plan_gql(
        "MATCH p = (a:PathVarA)-[e:PathVarRoad]->{2,2}(c:PathVarC) \
         RETURN CARDINALITY(e) AS e_hops",
    );
    let path_expand = plan.ops().iter().find_map(|op| match op {
        PlanOp::Expand {
            path_var,
            emit_path_binding,
            var_len,
            ..
        }
        | PlanOp::ExpandFilter {
            path_var,
            emit_path_binding,
            var_len,
            ..
        } if var_len.is_some() => Some((path_var.clone(), *emit_path_binding)),
        _ => None,
    });
    assert_eq!(
        path_expand,
        Some((Some("p".into()), false)),
        "edge group referenced in RETURN keeps path binding pruned when unused: {:?}",
        plan.ops()
    );

    let plan_return_p = plan_gql(
        "MATCH p = (a:PathVarA)-[e:PathVarRoad]->{2,2}(c:PathVarC) RETURN p, CARDINALITY(e) AS e_hops",
    );
    let result = store
        .execute_plan_query(&plan_return_p, &params(), GqlExecutionContext::default())
        .expect("var_len path variable");

    assert_eq!(result.rows.len(), 1);
    assert_eq!(result.rows[0].get("e_hops"), Some(&Value::Int64(2)));
    let Some(Value::Path(elements)) = result.rows[0].get("p") else {
        panic!(
            "expected path value for p, got {:?}",
            result.rows[0].get("p")
        );
    };
    assert_eq!(
        elements.len(),
        5,
        "path should alternate vertex/edge for 2 hops"
    );
}

#[cfg(feature = "cypher")]
#[test]
fn gql_var_len_where_inline_property_filters_on_last_hop_edge() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let a = store
        .insert_vertex_named(["VarLenWgtEqA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b = store
        .insert_vertex_named(["VarLenWgtEqMid"], Vec::<(&str, Value)>::new())
        .expect("b");
    let c = store
        .insert_vertex_named(["VarLenWgtEqC"], Vec::<(&str, Value)>::new())
        .expect("c");
    let label_id = crate::test_labels::edge_label_id_for_name("VarLenWgtEqRoad");
    crate::test_labels::install_test_edge_inline_property_profile(
        label_id,
        EdgeInlinePropertyProfile {
            byte_width: 2,
            encoding: EdgeInlinePropertyEncoding::RawU16,
        },
    );
    store
        .insert_directed_edge_with_inline_property_bytes(a, b, Some(label_id), &3u16.to_le_bytes())
        .unwrap();
    store
        .insert_directed_edge_with_inline_property_bytes(b, c, Some(label_id), &9u16.to_le_bytes())
        .unwrap();
    store
        .insert_directed_edge_with_inline_property_bytes(a, c, Some(label_id), &5u16.to_le_bytes())
        .unwrap();

    let plan = plan_gql(
        "MATCH (a:VarLenWgtEqA)-[e:VarLenWgtEqRoad]->{1,2}(c:VarLenWgtEqC) \
         WHERE e.distance = 5 RETURN e[-1].distance AS w",
    );
    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("var_len gleaph weight where");

    assert_eq!(result.rows.len(), 1);
    assert_eq!(result.rows[0].get("w"), Some(&Value::Uint16(5)));
}

/// Pins the residual group-property filter to **all-hop** quantification: the path `[9, 5]`
/// must be rejected even though its last hop matches, while `[5]` survives. An any-hop or
/// last-hop-only misimplementation would return two rows here. This is the residual twin of
/// `edge_inline_property_predicate` fusion (`var_len_edge_inline_property_predicate_fuses_at_
/// each_hop`), keeping schema-fused and residual plans result-equivalent.
#[cfg(feature = "cypher")]
#[test]
fn gql_var_len_where_group_property_requires_every_hop_to_match() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let a = store
        .insert_vertex_named(["VarLenAllHopA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b = store
        .insert_vertex_named(["VarLenAllHopMid"], Vec::<(&str, Value)>::new())
        .expect("b");
    let c = store
        .insert_vertex_named(["VarLenAllHopC"], Vec::<(&str, Value)>::new())
        .expect("c");
    let label_id = crate::test_labels::edge_label_id_for_name("VarLenAllHopRoad");
    crate::test_labels::install_test_edge_inline_property_profile(
        label_id,
        EdgeInlinePropertyProfile {
            byte_width: 2,
            encoding: EdgeInlinePropertyEncoding::RawU16,
        },
    );
    store
        .insert_directed_edge_with_inline_property_bytes(a, b, Some(label_id), &9u16.to_le_bytes())
        .unwrap();
    store
        .insert_directed_edge_with_inline_property_bytes(b, c, Some(label_id), &5u16.to_le_bytes())
        .unwrap();
    store
        .insert_directed_edge_with_inline_property_bytes(a, c, Some(label_id), &5u16.to_le_bytes())
        .unwrap();

    let plan = plan_gql(
        "MATCH (a:VarLenAllHopA)-[e:VarLenAllHopRoad]->{1,2}(c:VarLenAllHopC) \
         WHERE e.distance = 5 RETURN e[-1].distance AS w",
    );

    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("var_len all-hop where");

    assert_eq!(result.rows.len(), 1, "[9, 5] must fail, [5] must survive");
    assert_eq!(result.rows[0].get("w"), Some(&Value::Uint16(5)));
}

#[test]
fn var_len_edge_inline_property_predicate_fuses_at_each_hop() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let a = store
        .insert_vertex_named(["VarLenFusA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b = store
        .insert_vertex_named(["VarLenFusMid"], Vec::<(&str, Value)>::new())
        .expect("b");
    let c = store
        .insert_vertex_named(["VarLenFusC"], Vec::<(&str, Value)>::new())
        .expect("c");
    let label_id = crate::test_labels::edge_label_id_for_name("VarLenFusRoad");
    crate::test_labels::install_test_edge_inline_property_profile(
        label_id,
        EdgeInlinePropertyProfile {
            byte_width: 2,
            encoding: EdgeInlinePropertyEncoding::RawU16,
        },
    );
    store
        .insert_directed_edge_with_inline_property_bytes(a, b, Some(label_id), &7u16.to_le_bytes())
        .unwrap();
    store
        .insert_directed_edge_with_inline_property_bytes(b, c, Some(label_id), &5u16.to_le_bytes())
        .unwrap();

    let plan = plan(vec![
        PlanOp::NodeScan {
            variable: "a".into(),
            label: Some("VarLenFusA".into()),
            property_projection: None,
        },
        PlanOp::Expand {
            ordered_by: None,
            src: "a".into(),
            edge: "e".into(),
            dst: "c".into(),
            direction: EdgeDirection::PointingRight,
            label: Some("VarLenFusRoad".into()),
            label_expr: None,
            var_len: Some(VarLenSpec {
                min: 2,
                max: Some(2),
            }),
            indexed_edge_equality: None,
            edge_inline_property_predicate: Some(EdgeInlinePropertyPredicate {
                op: CmpOp::Eq,
                value: ScanValue::Literal(Value::Int64(5)),
            }),
            edge_inline_vector_predicate: None,
            edge_property_projection: None,
            dst_property_projection: None,
            hop_aux_binding: None,
            emit_edge_binding: true,
            near_group_var: None,
            far_group_var: None,
            path_var: None,
            emit_path_binding: false,
        },
        PlanOp::Project {
            columns: vec![project(var("c"), "c")],
            distinct: false,
        },
    ]);
    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("var_len inline property fusion");

    assert_eq!(
        result.rows.len(),
        0,
        "first hop weight 7 must be pruned by per-hop inline property predicate"
    );
}

#[test]
fn gql_where_inline_property_equality_filters_without_fusion_when_no_schema() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let a = store
        .insert_vertex_named(["VarLenFusGqlA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b = store
        .insert_vertex_named(["VarLenFusGqlMid"], Vec::<(&str, Value)>::new())
        .expect("b");
    let c = store
        .insert_vertex_named(["VarLenFusGqlC"], Vec::<(&str, Value)>::new())
        .expect("c");
    let label_id = crate::test_labels::edge_label_id_for_name("VarLenFusGqlRoad");
    crate::test_labels::install_test_edge_inline_property_profile(
        label_id,
        EdgeInlinePropertyProfile {
            byte_width: 2,
            encoding: EdgeInlinePropertyEncoding::RawU16,
        },
    );
    store
        .insert_directed_edge_with_inline_property_bytes(a, b, Some(label_id), &5u16.to_le_bytes())
        .unwrap();
    store
        .insert_directed_edge_with_inline_property_bytes(b, c, Some(label_id), &5u16.to_le_bytes())
        .unwrap();

    let plan = plan_gql(
        "MATCH (a:VarLenFusGqlA)-[e:VarLenFusGqlRoad]->(c:VarLenFusGqlMid) \
         WHERE e.distance = 5 RETURN c",
    );
    let has_inline_property_fusion = plan.ops().iter().any(|op| {
        matches!(
            op,
            PlanOp::Expand {
                edge_inline_property_predicate: Some(_),
                ..
            } | PlanOp::ExpandFilter {
                edge_inline_property_predicate: Some(_),
                ..
            }
        )
    });
    assert!(
        !has_inline_property_fusion,
        "planner without schema should not fuse e.distance into expand: {:?}",
        plan.ops()
    );

    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("execute query");

    assert_eq!(result.rows.len(), 1);
}

#[test]
fn gql_inline_property_equality_uses_edge_inline_property_predicate_expand() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let a = store
        .insert_vertex_named(["GqlBatchEqualA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b = store
        .insert_vertex_named(["GqlBatchEqualB"], Vec::<(&str, Value)>::new())
        .expect("b");
    let c = store
        .insert_vertex_named(["GqlBatchEqualC"], Vec::<(&str, Value)>::new())
        .expect("c");
    let label_id = crate::test_labels::edge_label_id_for_name("GqlBatchEqualRoad");
    crate::test_labels::install_test_edge_inline_property_profile(
        label_id,
        EdgeInlinePropertyProfile {
            byte_width: 2,
            encoding: EdgeInlinePropertyEncoding::RawU16,
        },
    );
    store
        .insert_directed_edge_with_inline_property_bytes(a, b, Some(label_id), &7u16.to_le_bytes())
        .unwrap();
    store
        .insert_directed_edge_with_inline_property_bytes(a, c, Some(label_id), &9u16.to_le_bytes())
        .unwrap();

    let plan = plan_gql(
        "MATCH (a:GqlBatchEqualA)-[e:GqlBatchEqualRoad]->(b) \
             WHERE e.distance = 7 RETURN b",
    );
    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("execute query");

    assert_eq!(result.rows.len(), 1);
}

#[test]
fn gql_inline_property_gt_uses_edge_inline_property_predicate_expand() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let a = store
        .insert_vertex_named(["GqlBatchGtA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b = store
        .insert_vertex_named(["GqlBatchGtB"], Vec::<(&str, Value)>::new())
        .expect("b");
    let c = store
        .insert_vertex_named(["GqlBatchGtC"], Vec::<(&str, Value)>::new())
        .expect("c");
    let label_id = crate::test_labels::edge_label_id_for_name("GqlBatchGtRoad");
    crate::test_labels::install_test_edge_inline_property_profile(
        label_id,
        EdgeInlinePropertyProfile {
            byte_width: 2,
            encoding: EdgeInlinePropertyEncoding::RawU16,
        },
    );
    store
        .insert_directed_edge_with_inline_property_bytes(a, b, Some(label_id), &7u16.to_le_bytes())
        .unwrap();
    store
        .insert_directed_edge_with_inline_property_bytes(a, c, Some(label_id), &9u16.to_le_bytes())
        .unwrap();

    let plan = plan_gql(
        "MATCH (a:GqlBatchGtA)-[e:GqlBatchGtRoad]->(b) \
             WHERE e.distance > 7 RETURN b",
    );
    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("execute query");

    assert_eq!(result.rows.len(), 1);
}

#[test]
fn gql_gleaph_vector_l2_uses_edge_inline_vector_predicate_expand() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let a = store
        .insert_vertex_named(["GqlVectorA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let near = store
        .insert_vertex_named(["GqlVectorB"], [("name", Value::Text("near".into()))])
        .expect("near");
    let far = store
        .insert_vertex_named(["GqlVectorB"], [("name", Value::Text("far".into()))])
        .expect("far");
    let label_id = crate::test_labels::edge_label_id_for_name("GqlVectorRoad");
    crate::test_labels::install_test_edge_inline_property_profile(
        label_id,
        EdgeInlinePropertyProfile {
            byte_width: 16,
            encoding: EdgeInlinePropertyEncoding::VectorF32 { dims: 4 },
        },
    );
    let near_bytes = f32_vector_bytes(&[1.0, 1.0, 1.0, 1.0]);
    let far_bytes = f32_vector_bytes(&[9.0, 9.0, 9.0, 9.0]);
    store
        .insert_directed_edge_with_inline_property_bytes(a, near, Some(label_id), &near_bytes)
        .unwrap();
    store
        .insert_directed_edge_with_inline_property_bytes(a, far, Some(label_id), &far_bytes)
        .unwrap();

    let mut parameters = params();
    parameters.insert(
        "q".into(),
        Value::List(vec![
            Value::Float32(1.0),
            Value::Float32(1.0),
            Value::Float32(1.0),
            Value::Float32(1.0),
        ]),
    );
    let plan = plan_gql(
        "MATCH (a:GqlVectorA)-[e:GqlVectorRoad]->(b:GqlVectorB) \
             WHERE GLEAPH.VECTOR.L2_SQUARED(e, $q) <= 4.0 RETURN b.name AS name",
    );
    let result = store
        .execute_plan_query(&plan, &parameters, GqlExecutionContext::default())
        .expect("execute query");

    assert_eq!(result.rows.len(), 1);
    assert_eq!(
        result.rows[0].get("name"),
        Some(&Value::Text("near".into()))
    );
}

#[test]
fn gql_gleaph_vector_dot_uses_edge_inline_vector_predicate_expand() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let a = store
        .insert_vertex_named(["GqlVectorDotA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let high = store
        .insert_vertex_named(["GqlVectorDotB"], [("name", Value::Text("high".into()))])
        .expect("high");
    let low = store
        .insert_vertex_named(["GqlVectorDotB"], [("name", Value::Text("low".into()))])
        .expect("low");
    let label_id = crate::test_labels::edge_label_id_for_name("GqlVectorDotRoad");
    crate::test_labels::install_test_edge_inline_property_profile(
        label_id,
        EdgeInlinePropertyProfile {
            byte_width: 16,
            encoding: EdgeInlinePropertyEncoding::VectorF32 { dims: 4 },
        },
    );
    let high_bytes = f32_vector_bytes(&[2.0, 2.0, 2.0, 2.0]);
    let low_bytes = f32_vector_bytes(&[0.1, 0.1, 0.1, 0.1]);
    store
        .insert_directed_edge_with_inline_property_bytes(a, high, Some(label_id), &high_bytes)
        .unwrap();
    store
        .insert_directed_edge_with_inline_property_bytes(a, low, Some(label_id), &low_bytes)
        .unwrap();

    let mut parameters = params();
    parameters.insert(
        "q".into(),
        Value::List(vec![
            Value::Float32(1.0),
            Value::Float32(1.0),
            Value::Float32(1.0),
            Value::Float32(1.0),
        ]),
    );
    let plan = plan_gql(
        "MATCH (a:GqlVectorDotA)-[e:GqlVectorDotRoad]->(b:GqlVectorDotB) \
             WHERE GLEAPH.VECTOR.DOT(e, $q) >= 4.0 RETURN b.name AS name",
    );
    let result = store
        .execute_plan_query(&plan, &parameters, GqlExecutionContext::default())
        .expect("execute query");

    assert_eq!(result.rows.len(), 1);
    assert_eq!(
        result.rows[0].get("name"),
        Some(&Value::Text("high".into()))
    );
}

#[test]
fn vector_dst_only_expand_filter_keeps_projection_fast_path_semantics() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let a = store
        .insert_vertex_named(["VectorDstOnlyFilterA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let keep = store
        .insert_vertex_named(
            ["VectorDstOnlyFilterB"],
            [
                ("age", Value::Int64(44)),
                ("name", Value::Text("keep".into())),
            ],
        )
        .expect("keep");
    let drop = store
        .insert_vertex_named(
            ["VectorDstOnlyFilterB"],
            [
                ("age", Value::Int64(10)),
                ("name", Value::Text("drop".into())),
            ],
        )
        .expect("drop");
    let label_id = crate::test_labels::edge_label_id_for_name("VectorDstOnlyFilterRoad");
    crate::test_labels::install_test_edge_inline_property_profile(
        label_id,
        EdgeInlinePropertyProfile {
            byte_width: 16,
            encoding: EdgeInlinePropertyEncoding::VectorF32 { dims: 4 },
        },
    );
    let near_bytes = f32_vector_bytes(&[1.0, 1.0, 1.0, 1.0]);
    store
        .insert_directed_edge_with_inline_property_bytes(a, keep, Some(label_id), &near_bytes)
        .unwrap();
    store
        .insert_directed_edge_with_inline_property_bytes(a, drop, Some(label_id), &near_bytes)
        .unwrap();

    let plan = plan(vec![
        PlanOp::NodeScan {
            variable: "a".into(),
            label: Some("VectorDstOnlyFilterA".into()),
            property_projection: None,
        },
        PlanOp::ExpandFilter {
            ordered_by: None,
            src: "a".into(),
            edge: "e".into(),
            dst: "b".into(),
            direction: EdgeDirection::PointingRight,
            label: Some("VectorDstOnlyFilterRoad".into()),
            label_expr: None,
            var_len: None,
            indexed_edge_equality: None,
            edge_inline_property_predicate: None,
            edge_inline_vector_predicate: Some(EdgeInlineVectorPredicate {
                metric: EdgeVectorMetric::L2Squared,
                query: ScanValue::Literal(Value::List(vec![
                    Value::Float32(1.0),
                    Value::Float32(1.0),
                    Value::Float32(1.0),
                    Value::Float32(1.0),
                ])),
                op: CmpOp::Le,
                threshold: ScanValue::Literal(Value::Float32(4.0)),
            }),
            dst_filter: vec![Expr::new(ExprKind::Compare {
                left: Box::new(prop("b", "age")),
                op: CmpOp::Gt,
                right: Box::new(Expr::new(ExprKind::Literal(Value::Int64(18)))),
            })],
            edge_property_projection: None,
            dst_property_projection: Some(vec!["name".into()].into()),
            hop_aux_binding: None,
            emit_edge_binding: false,
            near_group_var: None,
            far_group_var: None,
            path_var: None,
            emit_path_binding: false,
        },
        PlanOp::Project {
            columns: vec![project(prop("b", "name"), "name")],
            distinct: false,
        },
    ]);

    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("execute query");

    assert_eq!(result.rows.len(), 1);
    assert_eq!(
        result.rows[0].get("name"),
        Some(&Value::Text("keep".into()))
    );
}

#[test]
fn ascending_forward_fixed_label_candidates_use_batched_edge_inline_propertys() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let a = store
        .insert_vertex_named(["BatchExpandA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b = store
        .insert_vertex_named(["BatchExpandB"], Vec::<(&str, Value)>::new())
        .expect("b");
    let c = store
        .insert_vertex_named(["BatchExpandC"], Vec::<(&str, Value)>::new())
        .expect("c");
    let label_id = crate::test_labels::edge_label_id_for_name("BatchExpandRoad");
    crate::test_labels::install_test_edge_inline_property_profile(
        label_id,
        EdgeInlinePropertyProfile {
            byte_width: 2,
            encoding: EdgeInlinePropertyEncoding::RawU16,
        },
    );
    store
        .insert_directed_edge_with_inline_property_bytes(a, b, Some(label_id), &[1, 0])
        .unwrap();
    store
        .insert_directed_edge_with_inline_property_bytes(a, c, Some(label_id), &[2, 0])
        .unwrap();

    let mut out = Vec::new();
    super::expand_candidates_into(
        super::candidates::CandidateScan {
            store: &store,
            execution: &GqlExecutionContext::default(),
            src_id: a,
            direction: EdgeDirection::PointingRight,
            far_ends: FarEnds::Any,
        },
        super::candidates::CandidateFilters {
            indexed_edge_equality: None,
            edge_inline_property_predicate: None,
            edge_inline_vector_predicate: None,
            parameters: &params(),
        },
        Some(label_id),
        &mut out,
    )
    .expect("expand candidates");

    assert_eq!(out.len(), 2);
    assert_eq!(out[0].1.inline_property_bytes_slice(), &[1, 0]);
    assert_eq!(out[1].1.inline_property_bytes_slice(), &[2, 0]);
}

#[test]
fn ascending_reverse_fixed_label_candidates_use_batched_edge_inline_propertys() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let a = store
        .insert_vertex_named(["BatchReverseExpandA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b = store
        .insert_vertex_named(["BatchReverseExpandB"], Vec::<(&str, Value)>::new())
        .expect("b");
    let c = store
        .insert_vertex_named(["BatchReverseExpandC"], Vec::<(&str, Value)>::new())
        .expect("c");
    let label_id = crate::test_labels::edge_label_id_for_name("BatchReverseExpandRoad");
    crate::test_labels::install_test_edge_inline_property_profile(
        label_id,
        EdgeInlinePropertyProfile {
            byte_width: 2,
            encoding: EdgeInlinePropertyEncoding::RawU16,
        },
    );
    store
        .insert_directed_edge_with_inline_property_bytes(a, c, Some(label_id), &[1, 0])
        .unwrap();
    store
        .insert_directed_edge_with_inline_property_bytes(b, c, Some(label_id), &[2, 0])
        .unwrap();

    let mut out = Vec::new();
    super::expand_candidates_into(
        super::candidates::CandidateScan {
            store: &store,
            execution: &GqlExecutionContext::default(),
            src_id: c,
            direction: EdgeDirection::PointingLeft,
            far_ends: FarEnds::Any,
        },
        super::candidates::CandidateFilters {
            indexed_edge_equality: None,
            edge_inline_property_predicate: None,
            edge_inline_vector_predicate: None,
            parameters: &params(),
        },
        Some(label_id),
        &mut out,
    )
    .expect("expand candidates");

    assert_eq!(out.len(), 2);
    let mut values = out
        .iter()
        .map(|(_, binding)| binding.inline_property_bytes_slice().to_vec())
        .collect::<Vec<_>>();
    values.sort();
    assert_eq!(values, vec![vec![1, 0], vec![2, 0]]);
}

#[test]
fn forward_fixed_label_edge_inline_property_predicate_uses_batch_kernel() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let a = store
        .insert_vertex_named(["BatchEqualA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b = store
        .insert_vertex_named(["BatchEqualB"], Vec::<(&str, Value)>::new())
        .expect("b");
    let c = store
        .insert_vertex_named(["BatchEqualC"], Vec::<(&str, Value)>::new())
        .expect("c");
    let label_id = crate::test_labels::edge_label_id_for_name("BatchEqualRoad");
    crate::test_labels::install_test_edge_inline_property_profile(
        label_id,
        EdgeInlinePropertyProfile {
            byte_width: 2,
            encoding: EdgeInlinePropertyEncoding::RawU16,
        },
    );
    store
        .insert_directed_edge_with_inline_property_bytes(a, b, Some(label_id), &7u16.to_le_bytes())
        .unwrap();
    store
        .insert_directed_edge_with_inline_property_bytes(a, c, Some(label_id), &9u16.to_le_bytes())
        .unwrap();

    let equality = PreparedEdgeInlinePropertyPredicate::prepare(
        None,
        label_id,
        &EdgeInlinePropertyPredicate {
            op: CmpOp::Eq,
            value: ScanValue::Literal(Value::Uint16(7)),
        },
        &params(),
    )
    .expect("prepare")
    .expect("equality");
    let mut out = Vec::new();
    super::candidates::expand_candidates_matching_edge_inline_property_into(
        super::candidates::CandidateScan {
            store: &store,
            execution: &GqlExecutionContext::default(),
            src_id: a,
            direction: EdgeDirection::PointingRight,
            far_ends: FarEnds::Any,
        },
        label_id,
        &equality,
        &mut out,
    )
    .expect("expand candidates");

    assert_eq!(out.len(), 1);
    assert!(matches!(out[0].0, ExpandDst::Local(dst) if dst == b));
    assert_eq!(out[0].1.inline_property_bytes_slice(), &7u16.to_le_bytes());
}

#[test]
fn expand_plan_edge_inline_property_predicate_filters_candidates() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let a = store
        .insert_vertex_named(["PlanBatchEqualA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b = store
        .insert_vertex_named(["PlanBatchEqualB"], Vec::<(&str, Value)>::new())
        .expect("b");
    let c = store
        .insert_vertex_named(["PlanBatchEqualC"], Vec::<(&str, Value)>::new())
        .expect("c");
    let label_id = crate::test_labels::edge_label_id_for_name("PlanBatchEqualRoad");
    crate::test_labels::install_test_edge_inline_property_profile(
        label_id,
        EdgeInlinePropertyProfile {
            byte_width: 2,
            encoding: EdgeInlinePropertyEncoding::RawU16,
        },
    );
    store
        .insert_directed_edge_with_inline_property_bytes(a, b, Some(label_id), &7u16.to_le_bytes())
        .unwrap();
    store
        .insert_directed_edge_with_inline_property_bytes(a, c, Some(label_id), &9u16.to_le_bytes())
        .unwrap();

    let plan = plan(vec![
        PlanOp::NodeScan {
            variable: "a".into(),
            label: Some("PlanBatchEqualA".into()),
            property_projection: None,
        },
        PlanOp::Expand {
            ordered_by: None,
            src: "a".into(),
            edge: "e".into(),
            dst: "b".into(),
            direction: EdgeDirection::PointingRight,
            label: Some("PlanBatchEqualRoad".into()),
            label_expr: None,
            var_len: None,
            indexed_edge_equality: None,
            edge_inline_property_predicate: Some(EdgeInlinePropertyPredicate {
                op: CmpOp::Eq,
                value: ScanValue::Literal(Value::Uint16(7)),
            }),
            edge_inline_vector_predicate: None,
            edge_property_projection: None,
            dst_property_projection: None,
            hop_aux_binding: None,
            emit_edge_binding: true,
            near_group_var: None,
            far_group_var: None,
            path_var: None,
            emit_path_binding: false,
        },
        PlanOp::Project {
            columns: vec![project(var("b"), "b")],
            distinct: false,
        },
    ]);

    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("execute query");

    assert_eq!(result.rows.len(), 1);
    assert!(matches!(result.rows[0].get("b"), Some(Value::Record(_))));
}

#[test]
fn reverse_fixed_label_edge_inline_property_predicate_uses_batch_kernel() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let a = store
        .insert_vertex_named(["BatchReverseEqualA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b = store
        .insert_vertex_named(["BatchReverseEqualB"], Vec::<(&str, Value)>::new())
        .expect("b");
    let c = store
        .insert_vertex_named(["BatchReverseEqualC"], Vec::<(&str, Value)>::new())
        .expect("c");
    let label_id = crate::test_labels::edge_label_id_for_name("BatchReverseEqualRoad");
    crate::test_labels::install_test_edge_inline_property_profile(
        label_id,
        EdgeInlinePropertyProfile {
            byte_width: 2,
            encoding: EdgeInlinePropertyEncoding::RawU16,
        },
    );
    store
        .insert_directed_edge_with_inline_property_bytes(a, c, Some(label_id), &7u16.to_le_bytes())
        .unwrap();
    store
        .insert_directed_edge_with_inline_property_bytes(b, c, Some(label_id), &9u16.to_le_bytes())
        .unwrap();

    let equality = PreparedEdgeInlinePropertyPredicate::prepare(
        None,
        label_id,
        &EdgeInlinePropertyPredicate {
            op: CmpOp::Eq,
            value: ScanValue::Literal(Value::Uint16(7)),
        },
        &params(),
    )
    .expect("prepare")
    .expect("equality");
    let mut out = Vec::new();
    super::candidates::expand_candidates_matching_edge_inline_property_into(
        super::candidates::CandidateScan {
            store: &store,
            execution: &GqlExecutionContext::default(),
            src_id: c,
            direction: EdgeDirection::PointingLeft,
            far_ends: FarEnds::Any,
        },
        label_id,
        &equality,
        &mut out,
    )
    .expect("expand candidates");

    assert_eq!(out.len(), 1);
    assert!(matches!(out[0].0, ExpandDst::Local(dst) if dst == a));
    assert_eq!(out[0].1.inline_property_bytes_slice(), &7u16.to_le_bytes());
}

#[test]
fn overflow_hub_edge_inline_property_predicate_skips_dense_inline_property_probe() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let hub = store
        .insert_vertex_named(["OverflowProbeHub"], Vec::<(&str, Value)>::new())
        .expect("hub");
    let noise_dst = store
        .insert_vertex_named(["OverflowProbeNoiseDst"], Vec::<(&str, Value)>::new())
        .expect("noise dst");
    let match_dst = store
        .insert_vertex_named(["OverflowProbeMatchDst"], Vec::<(&str, Value)>::new())
        .expect("match dst");
    let label_id = crate::test_labels::edge_label_id_for_name("OverflowProbeRoad");
    crate::test_labels::install_test_edge_inline_property_profile(
        label_id,
        EdgeInlinePropertyProfile {
            byte_width: 2,
            encoding: EdgeInlinePropertyEncoding::RawU16,
        },
    );
    for _ in 0..33 {
        store
            .insert_directed_edge_with_inline_property_bytes(
                hub,
                noise_dst,
                Some(label_id),
                &1u16.to_le_bytes(),
            )
            .unwrap();
    }
    for _ in 0..3 {
        store
            .insert_directed_edge_with_inline_property_bytes(
                hub,
                match_dst,
                Some(label_id),
                &7u16.to_le_bytes(),
            )
            .unwrap();
    }

    let equality = PreparedEdgeInlinePropertyPredicate::prepare(
        None,
        label_id,
        &EdgeInlinePropertyPredicate {
            op: CmpOp::Eq,
            value: ScanValue::Literal(Value::Uint16(7)),
        },
        &params(),
    )
    .expect("prepare")
    .expect("equality");
    let mut out = Vec::new();
    super::candidates::expand_candidates_matching_edge_inline_property_into(
        super::candidates::CandidateScan {
            store: &store,
            execution: &GqlExecutionContext::default(),
            src_id: hub,
            direction: EdgeDirection::PointingRight,
            far_ends: FarEnds::Any,
        },
        label_id,
        &equality,
        &mut out,
    )
    .expect("expand candidates");

    assert_eq!(out.len(), 3);
    assert!(
        out.iter()
            .all(|(dst, _)| matches!(dst, ExpandDst::Local(id) if *id == match_dst))
    );
}

/// Incoming mirror of `overflow_hub_edge_inline_property_predicate_skips_dense_inline_property_probe`: many edges
/// point **into** an overflow-log hub, so `PointingLeft` inline-property-bytes-first expand routes through the
/// reverse value-batch/selected-slot path. Asserts exact incoming candidate identities after
/// phase-one filtering; LARA owns the selected range reads.
#[test]
fn incoming_overflow_hub_edge_inline_property_predicate_selects_exact_reverse_edges() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let hub = store
        .insert_vertex_named(["IncomingOverflowHub"], Vec::<(&str, Value)>::new())
        .expect("hub");
    let noise_src = store
        .insert_vertex_named(["IncomingOverflowNoiseSrc"], Vec::<(&str, Value)>::new())
        .expect("noise src");
    let match_src = store
        .insert_vertex_named(["IncomingOverflowMatchSrc"], Vec::<(&str, Value)>::new())
        .expect("match src");
    let label_id = crate::test_labels::edge_label_id_for_name("IncomingOverflowRoad");
    crate::test_labels::install_test_edge_inline_property_profile(
        label_id,
        EdgeInlinePropertyProfile {
            byte_width: 2,
            encoding: EdgeInlinePropertyEncoding::RawU16,
        },
    );
    for _ in 0..33 {
        store
            .insert_directed_edge_with_inline_property_bytes(
                noise_src,
                hub,
                Some(label_id),
                &1u16.to_le_bytes(),
            )
            .unwrap();
    }
    for _ in 0..3 {
        store
            .insert_directed_edge_with_inline_property_bytes(
                match_src,
                hub,
                Some(label_id),
                &7u16.to_le_bytes(),
            )
            .unwrap();
    }

    let equality = PreparedEdgeInlinePropertyPredicate::prepare(
        None,
        label_id,
        &EdgeInlinePropertyPredicate {
            op: CmpOp::Eq,
            value: ScanValue::Literal(Value::Uint16(7)),
        },
        &params(),
    )
    .expect("prepare")
    .expect("equality");
    let mut out = Vec::new();
    super::candidates::expand_candidates_matching_edge_inline_property_into(
        super::candidates::CandidateScan {
            store: &store,
            execution: &GqlExecutionContext::default(),
            src_id: hub,
            direction: EdgeDirection::PointingLeft,
            far_ends: FarEnds::Any,
        },
        label_id,
        &equality,
        &mut out,
    )
    .expect("expand candidates");

    assert_eq!(out.len(), 3);
    assert!(
        out.iter()
            .all(|(dst, _)| matches!(dst, ExpandDst::Local(id) if *id == match_src))
    );
    assert!(
        out.iter()
            .all(|(_, binding)| binding.inline_property_bytes_slice() == 7u16.to_le_bytes())
    );
}

fn f32_vector_bytes(values: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(values.len() * 4);
    for value in values {
        out.extend_from_slice(&value.to_le_bytes());
    }
    out
}

#[test]
fn forward_fixed_label_edge_vector_threshold_uses_batch_kernel() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let a = store
        .insert_vertex_named(["BatchVectorA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let near = store
        .insert_vertex_named(["BatchVectorNear"], Vec::<(&str, Value)>::new())
        .expect("near");
    let far = store
        .insert_vertex_named(["BatchVectorFar"], Vec::<(&str, Value)>::new())
        .expect("far");
    let label_id = crate::test_labels::edge_label_id_for_name("BatchVectorRoad");
    crate::test_labels::install_test_edge_inline_property_profile(
        label_id,
        EdgeInlinePropertyProfile {
            byte_width: 16,
            encoding: EdgeInlinePropertyEncoding::VectorF32 { dims: 4 },
        },
    );
    let near_bytes = f32_vector_bytes(&[1.0, 1.0, 1.0, 1.0]);
    let far_bytes = f32_vector_bytes(&[9.0, 9.0, 9.0, 9.0]);
    store
        .insert_directed_edge_with_inline_property_bytes(a, near, Some(label_id), &near_bytes)
        .unwrap();
    store
        .insert_directed_edge_with_inline_property_bytes(a, far, Some(label_id), &far_bytes)
        .unwrap();

    let predicate = PreparedEdgeInlineVectorThreshold::prepare(
        None,
        label_id,
        &EdgeInlineVectorPredicate {
            metric: EdgeVectorMetric::L2Squared,
            query: ScanValue::Literal(Value::List(vec![
                Value::Float32(1.0),
                Value::Float32(1.0),
                Value::Float32(1.0),
                Value::Float32(1.0),
            ])),
            op: CmpOp::Le,
            threshold: ScanValue::Literal(Value::Float32(4.0)),
        },
        &params(),
    )
    .expect("prepare")
    .expect("predicate");
    let mut out = Vec::new();
    super::candidates::expand_candidates_matching_edge_vector_threshold_into(
        super::candidates::CandidateScan {
            store: &store,
            execution: &GqlExecutionContext::default(),
            src_id: a,
            direction: EdgeDirection::PointingRight,
            far_ends: FarEnds::Any,
        },
        label_id,
        &predicate,
        &mut out,
    )
    .expect("expand candidates");

    assert_eq!(out.len(), 1);
    assert!(matches!(out[0].0, ExpandDst::Local(dst) if dst == near));
    assert_eq!(out[0].1.handle.owner_vertex_id, a);
    assert_eq!(
        out[0].1.inline_property_bytes_slice(),
        near_bytes.as_slice()
    );
}

#[test]
fn reverse_fixed_label_edge_vector_threshold_uses_batch_kernel() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let near = store
        .insert_vertex_named(["BatchVectorReverseNear"], Vec::<(&str, Value)>::new())
        .expect("near");
    let far = store
        .insert_vertex_named(["BatchVectorReverseFar"], Vec::<(&str, Value)>::new())
        .expect("far");
    let c = store
        .insert_vertex_named(["BatchVectorReverseC"], Vec::<(&str, Value)>::new())
        .expect("c");
    let label_id = crate::test_labels::edge_label_id_for_name("BatchVectorReverseRoad");
    crate::test_labels::install_test_edge_inline_property_profile(
        label_id,
        EdgeInlinePropertyProfile {
            byte_width: 16,
            encoding: EdgeInlinePropertyEncoding::VectorF32 { dims: 4 },
        },
    );
    let near_bytes = f32_vector_bytes(&[1.0, 1.0, 1.0, 1.0]);
    let far_bytes = f32_vector_bytes(&[9.0, 9.0, 9.0, 9.0]);
    store
        .insert_directed_edge_with_inline_property_bytes(near, c, Some(label_id), &near_bytes)
        .unwrap();
    store
        .insert_directed_edge_with_inline_property_bytes(far, c, Some(label_id), &far_bytes)
        .unwrap();

    let predicate = PreparedEdgeInlineVectorThreshold::prepare(
        None,
        label_id,
        &EdgeInlineVectorPredicate {
            metric: EdgeVectorMetric::L2Squared,
            query: ScanValue::Literal(Value::List(vec![
                Value::Float32(1.0),
                Value::Float32(1.0),
                Value::Float32(1.0),
                Value::Float32(1.0),
            ])),
            op: CmpOp::Le,
            threshold: ScanValue::Literal(Value::Float32(4.0)),
        },
        &params(),
    )
    .expect("prepare")
    .expect("predicate");
    let mut out = Vec::new();
    super::candidates::expand_candidates_matching_edge_vector_threshold_into(
        super::candidates::CandidateScan {
            store: &store,
            execution: &GqlExecutionContext::default(),
            src_id: c,
            direction: EdgeDirection::PointingLeft,
            far_ends: FarEnds::Any,
        },
        label_id,
        &predicate,
        &mut out,
    )
    .expect("expand candidates");

    assert_eq!(out.len(), 1);
    assert!(matches!(out[0].0, ExpandDst::Local(dst) if dst == near));
    assert_eq!(out[0].1.handle.owner_vertex_id, near);
    assert_eq!(
        out[0].1.inline_property_bytes_slice(),
        near_bytes.as_slice()
    );
}

#[test]
fn ascending_forward_fixed_label_without_edge_inline_propertys_keeps_scalar_scan() {
    let store = GraphStore::new();
    let a = store
        .insert_vertex_named(["ScalarExpandA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b = store
        .insert_vertex_named(["ScalarExpandB"], Vec::<(&str, Value)>::new())
        .expect("b");
    let label_id = crate::test_labels::edge_label_id_for_name("ScalarExpandRoad");
    store
        .insert_directed_edge_with_inline_property_bytes(a, b, Some(label_id), &[])
        .unwrap();

    let mut out = Vec::new();
    super::expand_candidates_into(
        super::candidates::CandidateScan {
            store: &store,
            execution: &GqlExecutionContext::default(),
            src_id: a,
            direction: EdgeDirection::PointingRight,
            far_ends: FarEnds::Any,
        },
        super::candidates::CandidateFilters {
            indexed_edge_equality: None,
            edge_inline_property_predicate: None,
            edge_inline_vector_predicate: None,
            parameters: &params(),
        },
        Some(label_id),
        &mut out,
    )
    .expect("expand candidates");

    assert_eq!(out.len(), 1);
    assert!(matches!(out[0].0, ExpandDst::Local(dst) if dst == b));
    assert!(out[0].1.inline_property_bytes_slice().is_empty());
}

#[test]
fn inline_property_rejects_edge_inline_property_width_mismatch() {
    let store = GraphStore::new();
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let a = store
        .insert_vertex_named(["MissingValueWgtA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b = store
        .insert_vertex_named(["MissingValueWgtB"], Vec::<(&str, Value)>::new())
        .expect("b");
    let label_id = crate::test_labels::edge_label_id_for_name("MissingValueWgtRoad");
    crate::test_labels::install_test_edge_inline_property_profile(
        label_id,
        EdgeInlinePropertyProfile {
            byte_width: 2,
            encoding: EdgeInlinePropertyEncoding::RawU16,
        },
    );
    let err = store
        .insert_directed_edge(a, b, Some(label_id))
        .expect_err("edge without value bytes must fail at insert");
    assert!(
        err.to_string().contains("expects 2 value bytes, got 0"),
        "unexpected error: {err}"
    );
}

#[test]
fn federated_neighbor_hit_preserves_remote_inline_property_bytes() {
    let hit = FederatedExpandNeighbor {
        shard_id: ShardId::new(99),
        neighbor_vertex_id: GlobalVertexId::new(ShardId::new(0), LocalVertexId::new(1)),
        neighbor_local_vertex_id: 2.into(),
        anchor_local_vertex_id: 3.into(),
        label_id_raw: 0,
        slot_index: 4u32,
        inline_property_bytes: vec![42, 0],
    };
    let binding = EdgeBinding::from_federated_neighbor_hit(&hit);
    assert_eq!(binding.inline_property_len(), 2);
    assert_eq!(binding.inline_property_bytes_slice(), &[42, 0]);
}

// --- ADR 0021 pending-purge read gate ---

#[test]
fn from_edge_gate_hides_pending_purge_local_destination() {
    let store = GraphStore::new();
    let a = store
        .insert_vertex_named(["PurgeGateSrc"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b = store
        .insert_vertex_named(["PurgeGateDst"], Vec::<(&str, Value)>::new())
        .expect("b");
    store
        .insert_directed_edge_named(a, b, Some("PurgeGateRel"), Vec::<(&str, Value)>::new())
        .expect("edge a->b");
    let edge = store
        .directed_out_edges(a)
        .expect("out edges")
        .into_iter()
        .find(|e| e.neighbor_vid() == b)
        .expect("edge to b");

    assert!(matches!(
        ExpandDst::from_edge(&edge),
        Ok(Some(ExpandDst::Local(v))) if v == b
    ));

    crate::facade::topology::change::begin_vertex_delete(b).expect("begin delete");
    assert!(
        matches!(ExpandDst::from_edge(&edge), Ok(None)),
        "edge to a pending-purge vertex must resolve to no candidate"
    );
    // Internal facade reads (alias rebuild, delete-edge collection) must still
    // see the back-edge so the purge can remove it.
    assert!(
        store
            .directed_out_edges(a)
            .expect("out edges")
            .iter()
            .any(|e| e.neighbor_vid() == b),
        "internal facade reads must not be gated by the detaching state"
    );

    // Once the detach drains, the edge itself is gone.
    store
        .run_maintenance_best_effort(crate::facade::bulk_ingest_finalize_maintenance_budget())
        .expect("drain the detach");
    assert!(
        store
            .directed_out_edges(a)
            .expect("out edges")
            .iter()
            .all(|e| e.neighbor_vid() != b),
        "the drained detach removes the back-edge"
    );
}

#[test]
fn expand_candidates_skip_pending_purge_neighbor() {
    let store = GraphStore::new();
    let a = store
        .insert_vertex_named(["PurgeCandSrc"], Vec::<(&str, Value)>::new())
        .expect("a");
    let kept = store
        .insert_vertex_named(["PurgeCandDst"], Vec::<(&str, Value)>::new())
        .expect("kept");
    let purged = store
        .insert_vertex_named(["PurgeCandDst"], Vec::<(&str, Value)>::new())
        .expect("purged");
    let label_id = crate::test_labels::edge_label_id_for_name("PurgeCandRel");
    store
        .insert_directed_edge_named(a, kept, Some("PurgeCandRel"), Vec::<(&str, Value)>::new())
        .expect("a->kept");
    store
        .insert_directed_edge_named(a, purged, Some("PurgeCandRel"), Vec::<(&str, Value)>::new())
        .expect("a->purged");

    crate::facade::topology::change::begin_vertex_delete(purged).expect("begin delete");

    let mut out = Vec::new();
    super::expand_candidates_into(
        super::candidates::CandidateScan {
            store: &store,
            execution: &GqlExecutionContext::default(),
            src_id: a,
            direction: EdgeDirection::PointingRight,
            far_ends: FarEnds::Any,
        },
        super::candidates::CandidateFilters {
            indexed_edge_equality: None,
            edge_inline_property_predicate: None,
            edge_inline_vector_predicate: None,
            parameters: &params(),
        },
        Some(label_id),
        &mut out,
    )
    .expect("expand candidates");

    assert_eq!(out.len(), 1, "the pending-purge neighbor must be skipped");
    assert!(matches!(out[0].0, ExpandDst::Local(dst) if dst == kept));
}

#[test]
fn expand_query_hides_pending_purge_neighbor() {
    let store = GraphStore::new();
    let a = store
        .insert_vertex_named(["PurgeQSrc"], Vec::<(&str, Value)>::new())
        .expect("a");
    let bob = store
        .insert_vertex_named(["PurgeQDst"], [("name", Value::Text("Bob".into()))])
        .expect("bob");
    let carol = store
        .insert_vertex_named(["PurgeQDst"], [("name", Value::Text("Carol".into()))])
        .expect("carol");
    store
        .insert_directed_edge_named(a, bob, Some("PurgeQKnows"), Vec::<(&str, Value)>::new())
        .expect("a->bob");
    store
        .insert_directed_edge_named(a, carol, Some("PurgeQKnows"), Vec::<(&str, Value)>::new())
        .expect("a->carol");

    let plan = plan_gql(
        "MATCH (a:PurgeQSrc)-[:PurgeQKnows]->(b:PurgeQDst) RETURN b.name AS b_name ORDER BY b_name",
    );

    let before = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("execute before purge");
    assert_eq!(before.rows.len(), 2);

    crate::facade::topology::change::begin_vertex_delete(bob).expect("begin delete");
    let during = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("execute during purge");
    assert_eq!(
        during.rows.len(),
        1,
        "expand must hide the pending neighbor"
    );
    assert_eq!(
        during.rows[0].get("b_name"),
        Some(&Value::Text("Carol".into()))
    );

    store
        .run_maintenance_best_effort(crate::facade::bulk_ingest_finalize_maintenance_budget())
        .expect("drain the detach");
    let after = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("execute after purge");
    assert_eq!(
        after.rows.len(),
        1,
        "the drained detach removed the edge for good"
    );
}

#[test]
fn expand_anonymous_target_hides_pending_purge_edge() {
    let store = GraphStore::new();
    let a = store
        .insert_vertex_named(["PurgeAnonSrc"], Vec::<(&str, Value)>::new())
        .expect("a");
    let bob = store
        .insert_vertex_named(["PurgeAnonDst"], Vec::<(&str, Value)>::new())
        .expect("bob");
    let carol = store
        .insert_vertex_named(["PurgeAnonDst"], Vec::<(&str, Value)>::new())
        .expect("carol");
    store
        .insert_directed_edge_named(a, bob, Some("PurgeAnonKnows"), [("since", Value::Int64(1))])
        .expect("a->bob");
    store
        .insert_directed_edge_named(
            a,
            carol,
            Some("PurgeAnonKnows"),
            [("since", Value::Int64(2))],
        )
        .expect("a->carol");

    // Anonymous target: the destination is not projected, only the edge is bound.
    let plan = plan_gql("MATCH (a:PurgeAnonSrc)-[e:PurgeAnonKnows]->() RETURN e.since AS since");

    let before = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("execute before purge");
    assert_eq!(before.rows.len(), 2);

    crate::facade::topology::change::begin_vertex_delete(bob).expect("begin delete");
    let during = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("execute during purge");
    assert_eq!(
        during.rows.len(),
        1,
        "anonymous-target edge to a pending-purge vertex must be hidden"
    );
}

#[test]
fn var_len_destination_label_filter_sees_the_vertex_binding() {
    // A projected destination binding is a record value, so a destination label filter planned
    // against the vertex used to be evaluated against the record and silently reject every row.
    let store = GraphStore::new();
    let a = store
        .insert_vertex_named(["VarLenFilterA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b = store
        .insert_vertex_named(["VarLenFilterB"], [("title", Value::Text("two".into()))])
        .expect("b");
    store
        .insert_directed_edge_named(a, b, Some("VarLenFilterRel"), Vec::<(&str, Value)>::new())
        .expect("a->b");

    let plan = plan_gql(
        "MATCH (a:VarLenFilterA)-[e:VarLenFilterRel]->{1,2}(b:VarLenFilterB) \
         RETURN b.title AS title",
    );
    let rows = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("variable-length path with a destination label")
        .rows;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get("title"), Some(&Value::Text("two".into())));
}

#[test]
fn vertex_label_filter_fails_closed_when_the_router_did_not_resolve_the_label() {
    let store = GraphStore::new();
    let a = store
        .insert_vertex_named(["VlUnresolvedA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b = store
        .insert_vertex_named(["VlUnresolvedB"], Vec::<(&str, Value)>::new())
        .expect("b");
    store
        .insert_directed_edge_named(a, b, Some("VlUnresolvedRel"), Vec::<(&str, Value)>::new())
        .expect("a->b");

    let plan = plan_gql("MATCH (a:VlUnresolvedA)-[e]->(b:VlUnresolvedB) RETURN b");
    // The table resolves the source label but not the destination label: the plan referenced it, so
    // this is a Router contract violation and must surface, not turn into an empty result.
    let table = ResolvedLabelTable {
        vertex: vec![ResolvedVertexLabel {
            name: "VlUnresolvedA".into(),
            id: crate::test_labels::vertex_label_id_for_name("VlUnresolvedA"),
        }],
        edge: Vec::new(),
    };
    let context = GqlExecutionContext {
        resolved_labels: Some(
            gleaph_graph_kernel::name_index::LabelIndex::try_from(table).expect("labels"),
        ),
        ..GqlExecutionContext::default()
    };
    let error = store
        .execute_plan_query(&plan, &params(), context)
        .expect_err("an unresolved vertex label must fail closed");
    assert!(
        matches!(
            error,
            PlanQueryError::MissingResolvedLabel {
                namespace: "node",
                ..
            }
        ),
        "{error:?}"
    );
}

#[test]
fn vertex_label_filter_uses_the_resolved_table_when_it_is_present() {
    let store = GraphStore::new();
    let a = store
        .insert_vertex_named(["VlResolvedA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b = store
        .insert_vertex_named(["VlResolvedB"], Vec::<(&str, Value)>::new())
        .expect("b");
    store
        .insert_directed_edge_named(a, b, Some("VlResolvedRel"), Vec::<(&str, Value)>::new())
        .expect("a->b");

    let plan = plan_gql("MATCH (a:VlResolvedA)-[e]->(b:VlResolvedB) RETURN b");
    let table = ResolvedLabelTable {
        vertex: ["VlResolvedA", "VlResolvedB"]
            .into_iter()
            .map(|name| ResolvedVertexLabel {
                name: name.to_owned(),
                id: crate::test_labels::vertex_label_id_for_name(name),
            })
            .collect(),
        edge: Vec::new(),
    };
    let context = GqlExecutionContext {
        resolved_labels: Some(
            gleaph_graph_kernel::name_index::LabelIndex::try_from(table).expect("labels"),
        ),
        ..GqlExecutionContext::default()
    };
    let rows = store
        .execute_plan_query(&plan, &params(), context)
        .expect("resolved labels")
        .rows;
    assert_eq!(rows.len(), 1);
}

#[test]
fn expand_to_a_proxy_yields_the_remote_vertex_it_stands_for() {
    use crate::facade::RemoteEdgeEnds;

    let store = GraphStore::new();
    configure_test_federation(&store);
    let source = store.insert_vertex().expect("source");
    let remote = GlobalVertexId::new(ShardId::new(1), LocalVertexId::new(7));
    store
        .insert_remote_edge(
            RemoteEdgeEnds::Outgoing {
                source,
                target: remote,
            },
            None,
            &[],
            Vec::new(),
            0.into(),
        )
        .expect("remote edge");

    let plan = plan_gql("MATCH (a)-[e]->(b) RETURN b");
    let result = store
        .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
        .expect("expand across a proxy");
    assert_eq!(result.rows.len(), 1, "the proxy is no vertex of its own");
}

/// The candidates of `scan` under `filters`, with one label, a label expression or neither.
fn candidates_of(
    scan: super::candidates::CandidateScan<'_>,
    filters: super::candidates::CandidateFilters<'_>,
    label: Option<EdgeLabelId>,
    label_expr: Option<&LabelExpr>,
) -> Vec<super::candidates::ExpandCandidate> {
    let mut out = Vec::new();
    super::expand_candidates_for_expand_op_into(scan, filters, label, label_expr, &mut out)
        .expect("expand candidates");
    out
}

/// A scan for the edges to one vertex yields what the scan of every edge yields for that vertex,
/// in the same order: in each direction, with and without a label, under each inline predicate,
/// for parallel edges, a self-loop, an undirected edge and a vertex with no edge.
#[test]
fn a_scan_to_one_far_end_yields_the_full_scans_candidates_for_it() {
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let store = GraphStore::new();
    let source = store.insert_vertex().expect("source");
    let ends: Vec<VertexId> = (0..4)
        .map(|_| store.insert_vertex().expect("end"))
        .chain([source])
        .collect();
    let valued = crate::test_labels::edge_label_id_for_name("FarEndValued");
    crate::test_labels::install_test_edge_inline_property_profile(
        valued,
        EdgeInlinePropertyProfile {
            byte_width: 2,
            encoding: EdgeInlinePropertyEncoding::RawU16,
        },
    );
    let plain = crate::test_labels::edge_label_id_for_name("FarEndPlain");
    // The last of `ends` but the source itself keeps no edge.
    for (position, &end) in ends.iter().enumerate().filter(|(at, _)| *at != 3) {
        let base = u16::try_from(position).expect("position");
        for value in [base + 7, 7, base + 1] {
            let bytes = value.to_le_bytes();
            for (from, to) in [(source, end), (end, source)] {
                store
                    .insert_directed_edge_with_inline_property_bytes(from, to, Some(valued), &bytes)
                    .expect("valued edge");
            }
            store
                .insert_undirected_edge_with_inline_property_bytes(
                    source,
                    end,
                    Some(valued),
                    &bytes,
                )
                .expect("undirected valued edge");
        }
        for (from, to) in [(source, end), (end, source)] {
            store
                .insert_directed_edge(from, to, Some(plain))
                .expect("plain edge");
        }
    }

    let seven = EdgeInlinePropertyPredicate {
        op: CmpOp::Eq,
        value: ScanValue::Literal(Value::Uint16(7)),
    };
    let execution = GqlExecutionContext::default();
    let parameters = params();
    let mut compared = 0;
    for direction in [
        EdgeDirection::PointingRight,
        EdgeDirection::PointingLeft,
        EdgeDirection::Undirected,
        EdgeDirection::LeftOrRight,
        EdgeDirection::LeftOrUndirected,
        EdgeDirection::UndirectedOrRight,
        EdgeDirection::AnyDirection,
    ] {
        for (label, predicate) in [
            (Some(valued), None),
            (Some(plain), None),
            (None, None),
            (Some(valued), Some(&seven)),
        ] {
            // An inline predicate reads directed buckets only.
            if predicate.is_some()
                && !matches!(
                    direction,
                    EdgeDirection::PointingRight
                        | EdgeDirection::PointingLeft
                        | EdgeDirection::LeftOrRight
                )
            {
                continue;
            }
            let read = |far_ends| {
                candidates_of(
                    super::candidates::CandidateScan {
                        store: &store,
                        execution: &execution,
                        src_id: source,
                        direction,
                        far_ends,
                    },
                    super::candidates::CandidateFilters {
                        indexed_edge_equality: None,
                        edge_inline_property_predicate: predicate,
                        edge_inline_vector_predicate: None,
                        parameters: &parameters,
                    },
                    label,
                    None,
                )
            };
            let every = read(FarEnds::Any);
            for &end in &ends {
                let expected: Vec<_> = every
                    .iter()
                    .filter(|(dst, _)| *dst == ExpandDst::Local(end))
                    .cloned()
                    .collect();
                compared += expected.len();
                assert_eq!(
                    read(FarEnds::Only(end)),
                    expected,
                    "{direction:?} {label:?} {predicate:?} to {end:?}"
                );
            }
        }
    }
    assert!(compared > 0, "the full scans found edges to compare");
}

/// The same for a vector threshold, and the pending-purge gate still hides the one far end.
#[test]
fn a_vector_scan_to_one_far_end_keeps_the_threshold_and_the_purge_gate() {
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    let store = GraphStore::new();
    let source = store.insert_vertex().expect("source");
    let near = store.insert_vertex().expect("near");
    let far = store.insert_vertex().expect("far");
    let label_id = crate::test_labels::edge_label_id_for_name("FarEndVector");
    crate::test_labels::install_test_edge_inline_property_profile(
        label_id,
        EdgeInlinePropertyProfile {
            byte_width: 16,
            encoding: EdgeInlinePropertyEncoding::VectorF32 { dims: 4 },
        },
    );
    for (end, coordinate) in [(near, 1.0), (far, 9.0), (near, 8.0)] {
        store
            .insert_directed_edge_with_inline_property_bytes(
                source,
                end,
                Some(label_id),
                &f32_vector_bytes(&[coordinate; 4]),
            )
            .expect("edge");
    }
    let predicate = EdgeInlineVectorPredicate {
        metric: EdgeVectorMetric::L2Squared,
        query: ScanValue::Literal(Value::List(vec![Value::Float32(1.0); 4])),
        op: CmpOp::Le,
        threshold: ScanValue::Literal(Value::Float32(4.0)),
    };
    let execution = GqlExecutionContext::default();
    let parameters = params();
    let read = |end| {
        candidates_of(
            super::candidates::CandidateScan {
                store: &store,
                execution: &execution,
                src_id: source,
                direction: EdgeDirection::PointingRight,
                far_ends: FarEnds::Only(end),
            },
            super::candidates::CandidateFilters {
                indexed_edge_equality: None,
                edge_inline_property_predicate: None,
                edge_inline_vector_predicate: Some(&predicate),
                parameters: &parameters,
            },
            Some(label_id),
            None,
        )
    };
    let found = read(near);
    assert_eq!(found.len(), 1, "one of the two parallel edges is near");
    assert_eq!(
        found[0].1.inline_property_bytes_slice(),
        f32_vector_bytes(&[1.0; 4]).as_slice()
    );
    assert!(
        read(far).is_empty(),
        "the edge to `far` is past the threshold"
    );

    crate::facade::topology::change::begin_vertex_delete(near).expect("begin delete");
    assert!(read(near).is_empty(), "a detaching far end is hidden");
}

/// `(a)-[e]->(b)` with both ends bound keeps every parallel edge between them and nothing else.
#[test]
fn an_expand_between_two_bound_vertices_binds_each_parallel_edge() {
    let store = GraphStore::new();
    let a = store
        .insert_vertex_named(["BoundEndsA"], Vec::<(&str, Value)>::new())
        .expect("a");
    let b = store
        .insert_vertex_named(["BoundEndsB"], Vec::<(&str, Value)>::new())
        .expect("b");
    let other = store
        .insert_vertex_named(["BoundEndsOther"], Vec::<(&str, Value)>::new())
        .expect("other");
    for (end, weight) in [(b, 1i64), (other, 2), (b, 3)] {
        store
            .insert_directed_edge_named(a, end, Some("BoundEndsRel"), [("w", Value::Int64(weight))])
            .expect("edge");
    }
    for (pattern, expected) in [
        ("(a)-[e:BoundEndsRel]->(b)", vec![1, 3]),
        ("(b)<-[e:BoundEndsRel]-(a)", vec![1, 3]),
        ("(a)-[e]-(b)", vec![1, 3]),
        ("(b)-[e:BoundEndsRel]->(a)", vec![]),
    ] {
        let plan = plan_gql(&format!(
            "MATCH (a:BoundEndsA), (b:BoundEndsB) MATCH {pattern} RETURN e.w AS w"
        ));
        let result = store
            .execute_plan_query(&plan, &params(), GqlExecutionContext::default())
            .expect("bound ends");
        let mut weights: Vec<i64> = result
            .rows
            .iter()
            .map(|row| match row.get("w") {
                Some(Value::Int64(weight)) => *weight,
                value => panic!("weight {value:?}"),
            })
            .collect();
        weights.sort_unstable();
        assert_eq!(weights, expected, "{pattern}");
    }
}
