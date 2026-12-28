//! Variable-length `Expand` / `ExpandFilter` (`{min,max}` quantifiers).

use std::collections::BTreeMap;
use std::sync::Arc;

use gleaph_graph_kernel::entry::EdgeLabelId;
use gleaph_graph_kernel::entry::VertexId;
use gleaph_graph_kernel::federation::GlobalVertexId;
use leaph_gql::Value;
use leaph_gql::ast::Expr;
use leaph_gql::types::PathElement;
use leaph_gql_planner::plan::PlanOp;

use super::super::bindings::{
    EdgeBinding, edge_bindings_along_var_len_path, hop_aux_group, hop_aux_scalar,
    vertices_along_var_len_path,
};
use super::super::context::ExecuteCtx;
use super::super::eval::ElementNames;
use super::super::path::{
    PathBinding, PathSearchNode, edge_element_id_bytes, local_shard_id,
    materialize_path_from_search_states,
};
use super::{
    ExpandDst, edge_binding_matches_label_expr, expand_candidates_for_expand_op_into,
    expand_dst_binding,
};
use crate::federation::{TraversalExpandSource, resolve_traversal_expand_source};
use crate::plan::query::error::PlanQueryError;
use crate::plan::query::executor::expand::{ExpandCommon, expand_common};
use crate::plan::query::executor::{PlanBinding, edge_to_projected_record};
use crate::plan::query::row::{Bound, PlanRow};

mod trail;

pub(crate) use trail::Trail;
pub(crate) use trail::{ElementValues, TrailPart};

/// Where a variable-length collection starts.
#[derive(Clone, Copy)]
pub(crate) enum VarLenStart<'a> {
    /// The expand's source, a vertex of this shard.
    Source(VertexId),
    /// The vertex of this shard a path walked on another shard arrived at (ADR 0163).
    Arrived { at: VertexId, trail: &'a Trail },
}

/// A row whose path reached a vertex of another shard, with the path so far.
#[derive(Debug)]
pub(crate) struct Crossing {
    pub(crate) row: PlanRow,
    pub(crate) trail: Trail,
}

/// What a variable-length collection does with a path that reaches a vertex of another shard.
pub(crate) enum VarLenCrossings<'a> {
    /// Drop it: the path ends where this shard's graph does.
    Stop,
    /// Hand it to a walk that continues it on that shard (ADR 0163).
    HandOff(&'a mut Vec<Crossing>),
}

/// Where a variable-length collection puts what it finds.
pub(crate) struct VarLenSink<'a> {
    pub(crate) rows: &'a mut Vec<PlanRow>,
    pub(crate) crossings: VarLenCrossings<'a>,
}

fn var_len_path_contains_vertex(
    states: &[PathSearchNode],
    mut state_idx: usize,
    vertex: VertexId,
) -> bool {
    loop {
        let state = &states[state_idx];
        if state.current == vertex {
            return true;
        }
        let Some(previous) = state.previous else {
            return false;
        };
        state_idx = previous;
    }
}

pub(crate) async fn execute_var_len_expand(
    op: &PlanOp,
    ctx: &ExecuteCtx<'_>,
    rows: Vec<PlanRow>,
    dst_filter: &[Expr],
    mut crossings: VarLenCrossings<'_>,
) -> Result<Vec<PlanRow>, PlanQueryError> {
    let src = expand_common(op).src;
    let label_id = var_len_label_id(op, ctx)?;
    let env = VarLenEnv {
        store: ctx.store,
        execution: &ctx.execution,
        parameters: ctx.parameters,
        caller: ctx.caller(),
    };
    let mut out = Vec::new();
    for row in rows {
        let direction = expand_common(op).direction;
        match resolve_traversal_expand_source(ctx.store, row.get(src.as_ref()), direction).await? {
            None => continue,
            Some(TraversalExpandSource::LocalCsr(src_id)) => {
                collect_var_len_expand_rows(
                    op,
                    &env,
                    &row,
                    VarLenStart::Source(src_id),
                    label_id,
                    dst_filter,
                    VarLenSink {
                        rows: &mut out,
                        crossings: crossings.reborrow(),
                    },
                )?;
            }
        }
    }
    Ok(out)
}

/// Walk on the paths other shards' runs of the variable-length expand `op` handed here, each from
/// the vertex its trail arrived at (ADR 0163).
pub(crate) fn continue_var_len_expand(
    op: &PlanOp,
    ctx: &ExecuteCtx<'_>,
    legs: Vec<(PlanRow, Trail)>,
    dst_filter: &[Expr],
    mut crossings: VarLenCrossings<'_>,
) -> Result<Vec<PlanRow>, PlanQueryError> {
    let label_id = var_len_label_id(op, ctx)?;
    let env = VarLenEnv {
        store: ctx.store,
        execution: &ctx.execution,
        parameters: ctx.parameters,
        caller: ctx.caller(),
    };
    let mut out = Vec::new();
    for (row, trail) in legs {
        let Some(at) = ctx.store.resolve_local_vertex(trail.arrival) else {
            continue;
        };
        collect_var_len_expand_rows(
            op,
            &env,
            &row,
            VarLenStart::Arrived { at, trail: &trail },
            label_id,
            dst_filter,
            VarLenSink {
                rows: &mut out,
                crossings: crossings.reborrow(),
            },
        )?;
    }
    Ok(out)
}

fn var_len_label_id(
    op: &PlanOp,
    ctx: &ExecuteCtx<'_>,
) -> Result<Option<EdgeLabelId>, PlanQueryError> {
    match expand_common(op).label {
        Some(label) => ctx
            .execution
            .resolved_edge_label_id(label)
            .map(Some)
            .ok_or_else(|| PlanQueryError::MissingResolvedLabel {
                namespace: "edge",
                name: label.to_owned(),
            }),
        None => Ok(None),
    }
}

impl VarLenCrossings<'_> {
    fn reborrow(&mut self) -> VarLenCrossings<'_> {
        match self {
            Self::Stop => VarLenCrossings::Stop,
            Self::HandOff(crossings) => VarLenCrossings::HandOff(crossings),
        }
    }
}

/// What a var-length collection runs against: the execution, its graph, and the evaluator over both.
///
/// Its two callers - the entry that owns the op and the streaming walk that has already built an evaluator - each hold these; the
/// eighteen other arguments this function used to take were the op's fields, which it now reads through `expand_common`.
pub(crate) struct VarLenEnv<'a> {
    pub(crate) store: &'a crate::facade::GraphStore,
    pub(crate) execution: &'a crate::gql_execution_context::GqlExecutionContext,
    pub(crate) parameters: &'a BTreeMap<String, Value>,
    pub(crate) caller: Option<candid::Principal>,
}

pub(crate) fn collect_var_len_expand_rows(
    op: &PlanOp,
    env: &VarLenEnv<'_>,
    row: &PlanRow,
    start: VarLenStart<'_>,
    label_id: Option<EdgeLabelId>,
    dst_filter: &[Expr],
    sink: VarLenSink<'_>,
) -> Result<(), PlanQueryError> {
    let ExpandCommon {
        edge,
        dst,
        direction,
        label_expr,
        var_len,
        emit_edge_binding,
        hop_aux_binding,
        near_group_var,
        far_group_var,
        path_var,
        emit_path_binding,
        indexed_edge_equality,
        edge_inline_property_predicate,
        edge_inline_vector_predicate,
        edge_property_projection,
        dst_property_projection,
        ..
    } = expand_common(op);
    let var_len = var_len.expect("a var-length collection is called for a var-length expansion");
    let VarLenEnv {
        store,
        execution,
        parameters,
        caller,
    } = env;
    let VarLenSink {
        rows: out,
        mut crossings,
    } = sink;
    // No vertex repeats on a path, so an unbounded one ends with the graph; it may run through
    // other shards' vertices, which this shard does not count.
    let max_hops = var_len.max.unwrap_or(u64::MAX);
    let min_hops = var_len.min;
    let (src_id, trail) = match start {
        VarLenStart::Source(src_id) => (src_id, None),
        VarLenStart::Arrived { at, trail } => (at, Some(trail)),
    };
    // This shard's vertices the path went through before it left and came back.
    let trail_here: Vec<VertexId> = trail.map_or_else(Vec::new, |trail| {
        trail
            .vertices
            .iter()
            .filter_map(|vertex| store.resolve_local_vertex(*vertex))
            .collect()
    });
    let element_id_key =
        crate::element_id_encoding::resolve_or_host_fixture(execution.element_id_encoding_key());
    let values = ElementValues {
        store,
        key: &element_id_key,
        names: ElementNames::new(
            execution.resolved_labels.as_ref(),
            execution.resolved_properties.as_ref(),
        ),
    };

    let mut states = vec![PathSearchNode {
        current: src_id,
        previous: None,
        edge: None,
        depth: trail.map_or(0, Trail::depth),
    }];
    let mut queue = vec![0usize];
    let mut head = 0usize;
    let mut candidates = Vec::new();
    let edge_key = emit_edge_binding.then(|| edge.to_string());
    let hop_aux_key = hop_aux_binding.map(ToString::to_string);
    let near_key = near_group_var.map(ToString::to_string);
    let far_key = far_group_var.map(ToString::to_string);
    let path_key = emit_path_binding
        .then(|| path_var.map(ToString::to_string))
        .flatten();
    let dst_key = dst.to_string();
    let shard_id = local_shard_id(store);

    while head < queue.len() {
        let state_idx = queue[head];
        head += 1;
        let depth = states[state_idx].depth;
        let current = states[state_idx].current;
        if depth >= min_hops && depth <= max_hops {
            let edge_dst = ExpandDst::Local(current);
            // Destination filters are planned against the *vertex* binding. Building the row
            // first projects the vertex into a record value when the plan reads properties from
            // it, and a label predicate (`IS LABELED`) on a record silently evaluates false -
            // which is how `(b:Film)` turned a working variable-length path into an empty result.
            // Evaluate the filters on the vertex, exactly like the fixed-hop path's
            // `vertex_row_matches_dst_filters`, and only then project.
            let dst_passes = row.admits_vertex(dst.as_ref(), edge_dst)
                && crate::plan::query::executor::vertex_row_matches_dst_filters(
                    store, parameters, dst, current, dst_filter, *caller, execution,
                )?;
            if dst_passes {
                let expanded = build_var_len_row(
                    super::RowBuildContext {
                        store,
                        execution,
                        row,
                        edge_key: edge_key.as_deref(),
                        hop_aux_key: hop_aux_key.as_deref(),
                        dst_key: dst_key.as_str(),
                        edge_property_projection,
                        dst_property_projection,
                    },
                    VarLenPathView {
                        near_key: near_key.as_deref(),
                        far_key: far_key.as_deref(),
                        path_key: path_key.as_deref(),
                        shard_id,
                        states: &states,
                        state_idx,
                        trail: trail.map(|trail| (trail, values)),
                    },
                    edge_dst,
                )?;
                out.extend(expanded);
            }
        }
        if depth >= max_hops {
            continue;
        }

        candidates.clear();
        expand_candidates_for_expand_op_into(
            super::candidates::CandidateScan {
                store,
                execution,
                src_id: current,
                direction,
                far_ends: crate::facade::topology::FarEnds::Any,
            },
            super::candidates::CandidateFilters {
                indexed_edge_equality,
                edge_inline_property_predicate,
                edge_inline_vector_predicate,
                parameters,
            },
            label_id,
            label_expr,
            &mut candidates,
        )?;
        for (edge_dst, edge_binding) in candidates.iter().cloned() {
            if let Some(expr) = label_expr
                && !edge_binding_matches_label_expr(execution, expr, &edge_binding)
            {
                continue;
            }
            let next = match edge_dst {
                ExpandDst::Local(next) => next,
                ExpandDst::Remote(vertex) => {
                    if let VarLenCrossings::HandOff(crossings) = &mut crossings
                        && !trail.is_some_and(|trail| trail.visits(vertex))
                    {
                        crossings.push(Crossing {
                            row: row.clone(),
                            trail: extend_trail(
                                &values,
                                TrailKeys {
                                    vertices: near_key.is_some() || far_key.is_some(),
                                    edges: edge_key.is_some(),
                                    hop_aux: hop_aux_key.is_some(),
                                    path: path_key.is_some(),
                                    edge_property_projection,
                                    execution,
                                    shard_id,
                                    origin: None,
                                },
                                trail,
                                (&states, state_idx),
                                &edge_binding,
                                vertex,
                            )?,
                        });
                    }
                    continue;
                }
            };
            if var_len_path_contains_vertex(&states, state_idx, next) || trail_here.contains(&next)
            {
                continue;
            }
            let next_depth = depth + 1;
            let next_state_idx = states.len();
            states.push(PathSearchNode {
                current: next,
                previous: Some(state_idx),
                edge: Some(edge_binding),
                depth: next_depth,
            });
            queue.push(next_state_idx);
        }
    }
    Ok(())
}

/// The path state a var-length row is built from: the run so far, where in it the row sits, and the keys the hop binds.
///
/// Six values - three `Option<&str>` keys, a shard id, the state slice and an index into it - so a call site could name the far key where
/// the path key belongs.
#[derive(Clone, Copy)]
struct VarLenPathView<'a> {
    near_key: Option<&'a str>,
    far_key: Option<&'a str>,
    path_key: Option<&'a str>,
    shard_id: gleaph_graph_kernel::federation::ShardId,
    states: &'a [PathSearchNode],
    state_idx: usize,
    /// The path other shards walked before it arrived at the run's first state (ADR 0163).
    trail: Option<(&'a Trail, ElementValues<'a>)>,
}

fn build_var_len_row(
    context: super::RowBuildContext<'_>,
    path: VarLenPathView<'_>,
    dst: ExpandDst,
) -> Result<Option<PlanRow>, PlanQueryError> {
    let super::RowBuildContext {
        store,
        execution,
        row,
        edge_key,
        hop_aux_key,
        dst_key,
        edge_property_projection,
        dst_property_projection,
    } = context;
    let VarLenPathView {
        near_key,
        far_key,
        path_key,
        shard_id,
        states,
        state_idx,
        trail,
    } = path;
    // With a trail, each part of the path is its value after the trail's: the elements before
    // the run's first state are not this shard's.
    let arrival = PlanBinding::Vertex(states[0].current);
    let continued = |part: TrailPart, binding: PlanBinding| match trail {
        Some((trail, values)) => values.continued(trail, part, &binding, &arrival),
        None => Ok(binding),
    };
    let dst_binding = expand_dst_binding(store, execution, dst, dst_property_projection)?;
    let mut updates = vec![(dst_key, Bound::vertex(dst, dst_binding))];
    let path_edges = (edge_key.is_some() || hop_aux_key.is_some()).then(|| {
        edge_bindings_along_var_len_path(
            states,
            state_idx,
            |state| state.edge.as_ref(),
            |state| state.previous,
        )
    });
    if let Some(edge_key) = edge_key {
        let edges = path_edges
            .as_ref()
            .expect("edge or hop_aux requested path edges");
        let edge_binding = if edge_property_projection.is_some_and(|props| !props.is_empty()) {
            let list = edges
                .iter()
                .cloned()
                .map(|edge| {
                    edge_to_projected_record(
                        store,
                        execution,
                        edge,
                        edge_property_projection.expect("checked non-empty"),
                    )
                })
                .collect::<Result<Vec<_>, _>>()?;
            PlanBinding::Value(Value::List(list))
        } else {
            PlanBinding::EdgeGroup(edges.clone())
        };
        updates.push((edge_key, continued(TrailPart::Edges, edge_binding)?.into()));
    }
    if let Some(hop_aux_key) = hop_aux_key {
        let edges = path_edges
            .as_ref()
            .expect("edge or hop_aux requested path edges");
        let hop_aux = PlanBinding::Value(hop_aux_group(edges));
        updates.push((hop_aux_key, continued(TrailPart::HopAux, hop_aux)?.into()));
    }
    if let Some(near_key) = near_key {
        let vertices = vertices_along_var_len_path(
            states,
            state_idx,
            |state| state.current,
            |state| state.edge.is_some(),
            |state| state.previous,
            true,
        );
        let near = PlanBinding::VertexGroup(vertices);
        updates.push((near_key, continued(TrailPart::NearVertices, near)?.into()));
    }
    if let Some(far_key) = far_key {
        let vertices = vertices_along_var_len_path(
            states,
            state_idx,
            |state| state.current,
            |state| state.edge.is_some(),
            |state| state.previous,
            false,
        );
        let far = PlanBinding::VertexGroup(vertices);
        updates.push((far_key, continued(TrailPart::FarVertices, far)?.into()));
    }
    if let Some(path_key) = path_key {
        let path = PlanBinding::Path(PathBinding {
            shard_id,
            states: Arc::new(states.to_vec()),
            leaf_state_idx: state_idx,
        });
        updates.push((path_key, continued(TrailPart::Path, path)?.into()));
    }
    Ok(row.bind(updates))
}

/// Which parts of the path the expand binds, so a trail carries those and no more.
pub(crate) struct TrailKeys<'a> {
    pub(crate) vertices: bool,
    pub(crate) edges: bool,
    pub(crate) hop_aux: bool,
    pub(crate) path: bool,
    pub(crate) edge_property_projection: Option<&'a [leaph_gql_planner::plan::Str]>,
    pub(crate) execution: &'a crate::gql_execution_context::GqlExecutionContext,
    pub(crate) shard_id: gleaph_graph_kernel::federation::ShardId,
    /// The shortest-path search's origin row, when a search begins its trail here.
    pub(crate) origin: Option<&'a [u8]>,
}

/// The trail of a path that leaves this shard: `before` (when it came from another shard), this
/// shard's run up to `at`, and the hop over `edge` to `arrival`.
pub(crate) fn extend_trail(
    values: &ElementValues<'_>,
    keys: TrailKeys<'_>,
    before: Option<&Trail>,
    (states, at): (&[PathSearchNode], usize),
    edge: &EdgeBinding,
    arrival: GlobalVertexId,
) -> Result<Trail, PlanQueryError> {
    let mut run = Vec::new();
    let mut idx = Some(at);
    while let Some(i) = idx {
        let state = &states[i];
        run.push(state);
        idx = state.previous;
    }
    run.reverse();
    let mut vertices = before.map_or_else(Vec::new, |trail| trail.vertices.clone());
    for state in &run {
        vertices.push(
            values
                .store
                .global_vertex_id(state.current)
                .ok_or_else(|| PlanQueryError::MissingBinding {
                    variable: format!("global vertex id for {:?}", state.current),
                })?,
        );
    }
    let mut hops: Vec<EdgeBinding> = run.iter().filter_map(|state| state.edge.clone()).collect();
    hops.push(edge.clone());
    let carried = |part: Option<&Vec<Value>>| part.cloned().unwrap_or_default();
    let vertex_values = if keys.vertices {
        let mut list = carried(before.and_then(|trail| trail.vertex_values.as_ref()));
        for state in &run {
            list.push(values.value(&PlanBinding::Vertex(state.current))?);
        }
        Some(list)
    } else {
        None
    };
    let edges = if keys.edges {
        let mut list = carried(before.and_then(|trail| trail.edges.as_ref()));
        for hop in &hops {
            list.push(match keys.edge_property_projection {
                Some(props) if !props.is_empty() => {
                    edge_to_projected_record(values.store, keys.execution, hop.clone(), props)?
                }
                _ => values.value(&PlanBinding::Edge(hop.clone()))?,
            });
        }
        Some(list)
    } else {
        None
    };
    let hop_aux = keys.hop_aux.then(|| {
        let mut list = carried(before.and_then(|trail| trail.hop_aux.as_ref()));
        list.extend(hops.iter().map(hop_aux_scalar));
        list
    });
    let path = if keys.path {
        let mut elements = before
            .and_then(|trail| trail.path.clone())
            .unwrap_or_default();
        if let Value::Path(run) =
            materialize_path_from_search_states(values.store, values.key, keys.shard_id, states, at)
        {
            elements.extend(run);
        }
        elements.push(PathElement::Edge(
            edge_element_id_bytes(values.key, keys.shard_id, edge.handle)?.into(),
        ));
        Some(elements)
    } else {
        None
    };
    Ok(Trail {
        arrival,
        vertices,
        vertex_values,
        edges,
        hop_aux,
        path,
        origin: keys
            .origin
            .map(<[u8]>::to_vec)
            .or_else(|| before.and_then(|trail| trail.origin.clone())),
        cost: None,
    })
}
