//! The part of a variable-length path that other shards walked (ADR 0163).
//!
//! A path that reaches a vertex of another shard cannot take this shard's vertices and edges
//! along, only what the expand binds them to: their values, their element ids for the path, and
//! the vertices' global ids so the receiver keeps the path free of repeated vertices. The
//! receiver walks on from the vertex the path arrived at and puts its own part after the trail.

use gleaph_graph_kernel::federation::{ElementIdEncodingKey, GlobalVertexId};
use leaph_gql::Value;
use leaph_gql::types::PathElement;

use crate::facade::GraphStore;
use crate::plan::query::error::PlanQueryError;
use crate::plan::query::executor::eval::ElementNames;
use crate::plan::query::executor::{PlanBinding, binding_to_value};

/// The path a variable-length expand walked before it reached this shard.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Trail {
    /// The vertex of this shard the last hop arrived at.
    pub(crate) arrival: GlobalVertexId,
    /// The vertices before `arrival`, from the path's start.
    pub(crate) vertices: Vec<GlobalVertexId>,
    /// `vertices` as the query returns them, when the expand binds its endpoint groups.
    pub(crate) vertex_values: Option<Vec<Value>>,
    /// Every hop's edge as the expand binds it, when it binds the edge variable.
    pub(crate) edges: Option<Vec<Value>>,
    /// Every hop's edge inline bytes, when the expand binds its per-hop auxiliary variable.
    pub(crate) hop_aux: Option<Vec<Value>>,
    /// The path up to the last hop's edge, when the expand binds a path variable.
    pub(crate) path: Option<Vec<PathElement>>,
    /// For a shortest-path search, the row it began from, as the shard that began it encoded it
    /// (ADR 0164).
    pub(crate) origin: Option<Vec<u8>>,
    /// For a shortest-path search, the cost of the path so far (ADR 0164).
    pub(crate) cost: Option<Value>,
}

impl Trail {
    /// Hops walked before arriving here.
    pub(crate) fn depth(&self) -> u64 {
        u64::try_from(self.vertices.len()).unwrap_or(u64::MAX)
    }

    /// Whether the path already went through `vertex`.
    pub(crate) fn visits(&self, vertex: GlobalVertexId) -> bool {
        vertex == self.arrival || self.vertices.contains(&vertex)
    }
}

/// Which part of a variable-length row a binding is, so the trail's part goes before it.
#[derive(Clone, Copy)]
pub(crate) enum TrailPart {
    Edges,
    HopAux,
    NearVertices,
    /// The far endpoints: the trail's vertices but its first, then the arrival, then this shard's.
    FarVertices,
    Path,
}

/// What reads this shard's elements into the values a trail holds.
#[derive(Clone, Copy)]
pub(crate) struct ElementValues<'a> {
    pub(crate) store: &'a GraphStore,
    pub(crate) key: &'a ElementIdEncodingKey,
    pub(crate) names: ElementNames<'a>,
}

impl ElementValues<'_> {
    pub(crate) fn value(&self, binding: &PlanBinding) -> Result<Value, PlanQueryError> {
        binding_to_value(self.store, self.key, self.names, binding)
    }

    /// `local`, the binding this shard's part of the path gives `part`, with the trail before it.
    pub(crate) fn continued(
        &self,
        trail: &Trail,
        part: TrailPart,
        local: &PlanBinding,
        arrival: &PlanBinding,
    ) -> Result<PlanBinding, PlanQueryError> {
        let local = self.value(local)?;
        let carried = |values: &Option<Vec<Value>>| values.clone().unwrap_or_default();
        let joined = match (part, local) {
            (TrailPart::Edges, Value::List(local)) => {
                Value::List(join(carried(&trail.edges), local))
            }
            (TrailPart::HopAux, Value::List(local)) => {
                Value::List(join(carried(&trail.hop_aux), local))
            }
            (TrailPart::NearVertices, Value::List(local)) => {
                Value::List(join(carried(&trail.vertex_values), local))
            }
            (TrailPart::FarVertices, Value::List(local)) => {
                let mut far: Vec<Value> =
                    carried(&trail.vertex_values).into_iter().skip(1).collect();
                far.push(self.value(arrival)?);
                Value::List(join(far, local))
            }
            (TrailPart::Path, Value::Path(local)) => {
                Value::Path(join(trail.path.clone().unwrap_or_default(), local))
            }
            _ => {
                return Err(PlanQueryError::UnsupportedOp(
                    "variable-length binding has no shape a trail continues",
                ));
            }
        };
        Ok(PlanBinding::Value(joined))
    }
}

fn join<T>(mut head: Vec<T>, tail: Vec<T>) -> Vec<T> {
    head.extend(tail);
    head
}
