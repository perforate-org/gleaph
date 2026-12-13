//! Elements of another shard that a walk brought along (ADR 0162).
//!
//! A row that leaves a shard cannot take that shard's vertices and edges with it, only what they
//! read as: their element ids, labels, the properties the plan names, and the value `RETURN`
//! gives them. The receiving shard reads those instead of its own store.

use std::sync::Arc;

use gleaph_graph_kernel::entry::{PropertyId, VertexLabelId};
use gleaph_graph_kernel::federation::GlobalVertexId;
use leaph_gql::Value;

use super::super::error::PlanQueryError;
use super::context::QueryExprEvaluator;
use super::path::{edge_element_id_bytes, local_shard_id, vertex_element_id_bytes};
use super::{PlanBinding, binding_to_value};

/// A vertex or edge of another shard, as the sending shard read it.
#[derive(Clone, Debug, PartialEq)]
pub struct CarriedElement {
    vertex: Option<GlobalVertexId>,
    element_id: Value,
    labels: Vec<VertexLabelId>,
    properties: Vec<(PropertyId, Value)>,
    value: Value,
}

impl CarriedElement {
    pub(crate) fn new(
        vertex: Option<GlobalVertexId>,
        element_id: Value,
        labels: Vec<VertexLabelId>,
        properties: Vec<(PropertyId, Value)>,
        value: Value,
    ) -> Self {
        Self {
            vertex,
            element_id,
            labels,
            properties,
            value,
        }
    }

    /// The vertex it is, when it is a vertex.
    pub(crate) fn vertex(&self) -> Option<GlobalVertexId> {
        self.vertex
    }

    /// `ELEMENT_ID` of the element.
    pub(crate) fn element_id(&self) -> &Value {
        &self.element_id
    }

    /// What `RETURN` of the element gives.
    pub(crate) fn value(&self) -> &Value {
        &self.value
    }

    /// The vertex's labels (none for an edge).
    pub(crate) fn labels(&self) -> &[VertexLabelId] {
        &self.labels
    }

    /// The carried properties, in the order the sender read them.
    pub(crate) fn properties(&self) -> &[(PropertyId, Value)] {
        &self.properties
    }

    /// Property `property`; NULL when the element has none, as for an element read in place.
    pub(crate) fn property(&self, property: PropertyId) -> Value {
        self.properties
            .iter()
            .find(|(id, _)| *id == property)
            .map_or(Value::Null, |(_, value)| value.clone())
    }

    /// Whether the element carries `label`, or any label for `None`.
    pub(crate) fn has_label(&self, label: Option<VertexLabelId>) -> bool {
        match label {
            Some(label) => self.labels.contains(&label),
            None => !self.labels.is_empty(),
        }
    }
}

impl QueryExprEvaluator<'_> {
    /// What `binding` becomes when its row leaves this shard: a vertex or edge of this shard is
    /// read into a [`CarriedElement`], a group or path into its value; a remote vertex, a value
    /// and an element already carried stay as they are.
    pub(crate) fn carry(&self, binding: &PlanBinding) -> Result<PlanBinding, PlanQueryError> {
        let names = self.names();
        let value = || binding_to_value(self.store, &self.element_id_key, names, binding);
        Ok(match binding {
            PlanBinding::Vertex(vertex_id) => {
                let global = self.store.global_vertex_id(*vertex_id).ok_or_else(|| {
                    PlanQueryError::MissingBinding {
                        variable: format!("global vertex id for {vertex_id:?}"),
                    }
                })?;
                let properties = self
                    .plan_properties()
                    .filter_map(|(id, _)| {
                        self.store
                            .vertex_property(*vertex_id, id)
                            .map(|value| (id, value))
                    })
                    .collect();
                PlanBinding::Carried(Arc::new(CarriedElement::new(
                    Some(global),
                    Value::Bytes(vertex_element_id_bytes(
                        self.store,
                        &self.element_id_key,
                        *vertex_id,
                    )?),
                    self.store.vertex_labels(*vertex_id),
                    properties,
                    value()?,
                )))
            }
            PlanBinding::Edge(edge) => {
                let mut properties = Vec::new();
                for (id, name) in self.plan_properties() {
                    let value = self.read_edge_binding_property(edge, name)?;
                    if value != Value::Null {
                        properties.push((id, value));
                    }
                }
                PlanBinding::Carried(Arc::new(CarriedElement::new(
                    None,
                    Value::Bytes(edge_element_id_bytes(
                        &self.element_id_key,
                        local_shard_id(self.store),
                        edge.handle,
                    )?),
                    Vec::new(),
                    properties,
                    value()?,
                )))
            }
            PlanBinding::EdgeGroup(_)
            | PlanBinding::VertexGroup(_)
            | PlanBinding::Path(_)
            | PlanBinding::PathGroup(_) => PlanBinding::Value(value()?),
            PlanBinding::RemoteVertex(_) | PlanBinding::Value(_) | PlanBinding::Carried(_) => {
                binding.clone()
            }
        })
    }

    /// The properties the plan names: the ones the Router resolved for this call.
    fn plan_properties(&self) -> impl Iterator<Item = (PropertyId, &str)> {
        self.resolved_properties
            .into_iter()
            .flat_map(gleaph_graph_kernel::name_index::PropertyIndex::iter)
    }
}
