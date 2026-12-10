//! Plan execution bindings: edge handles with stored inline property bytes.

use std::sync::Arc;

use crate::facade::topology::CanonicalEdgeOccurrence;
use gleaph_graph_kernel::entry::{Edge, EdgeInlinePropertyBytes};
use gleaph_graph_kernel::entry::{VertexId, VertexRef};
use gleaph_graph_kernel::federation::{FederatedExpandNeighbor, ShardId};
use leaph_gql::Value;

use crate::facade::{EdgeHandle, GraphStore, GraphStoreError};

use super::super::error::PlanQueryError;

/// Edge variable binding for one traversal hop: stable handle plus stored inline property bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EdgeBinding {
    /// Physical or alias-key handle produced by the traversal that produced this binding.
    pub handle: EdgeHandle,
    /// Eager canonical handle for bindings whose occurrence is already canonical.
    /// Deferred bindings resolve through `canonical_occurrence` on sidecar access.
    pub canonical_handle: EdgeHandle,
    /// Reverse or undirected occurrences are resolved only if a sidecar read needs them.
    canonical_occurrence: Option<CanonicalEdgeOccurrence>,
    /// Inline property bytes stored on the edge record (empty for labels without them).
    pub inline_property: EdgeInlinePropertyBytes,
}

impl EdgeBinding {
    /// The stored inline property bytes.
    #[inline]
    #[must_use]
    pub fn inline_property_bytes_slice(&self) -> &[u8] {
        self.inline_property.as_slice()
    }

    /// Width of the stored inline property bytes; zero when the label stores none.
    #[inline]
    #[must_use]
    pub fn inline_property_len(&self) -> usize {
        self.inline_property.len()
    }

    /// Binding for an edge record read at `handle`, which must already be canonical.
    #[must_use]
    pub fn from_edge(handle: EdgeHandle, edge: Edge) -> Self {
        Self {
            handle,
            canonical_handle: handle,
            canonical_occurrence: None,
            inline_property: edge.inline_property,
        }
    }

    pub(crate) fn with_canonical_occurrence(mut self, occurrence: CanonicalEdgeOccurrence) -> Self {
        self.canonical_occurrence = Some(occurrence);
        self
    }

    pub(crate) fn resolved_canonical_handle(
        &self,
        store: &GraphStore,
    ) -> Result<EdgeHandle, GraphStoreError> {
        self.canonical_occurrence
            .map_or(Ok(self.canonical_handle), |occurrence| {
                store.canonical_edge_handle_from_occurrence(occurrence)
            })
    }

    /// Edge binding from a federated wire hit on another shard (no local CSR hydration).
    #[must_use]
    pub fn from_federated_neighbor_hit(hit: &FederatedExpandNeighbor) -> Self {
        let handle = edge_handle_from_federated_hit_wire(hit);
        Self {
            handle,
            canonical_handle: handle,
            canonical_occurrence: None,
            inline_property: hit.inline_property(),
        }
    }

    /// Binding for a federated expand hit, read from this shard's record when the hit's edge is
    /// stored here and taken from the wire otherwise.
    ///
    /// # Errors
    ///
    /// Returns a [`GraphStoreError`] when reading the candidate edge records fails.
    pub fn from_federated_hit(
        store: &GraphStore,
        hit: &FederatedExpandNeighbor,
    ) -> Result<Self, GraphStoreError> {
        let handle = edge_handle_for_federated_hit(store, hit)?;
        if let Some(edge) = store.find_outgoing_edge_record(handle)? {
            return Ok(Self::from_edge(handle, edge));
        }
        Ok(Self::from_federated_neighbor_hit(hit))
    }
}

fn edge_handle_from_federated_hit_wire(hit: &FederatedExpandNeighbor) -> EdgeHandle {
    let label_id = gleaph_graph_kernel::entry::TaggedEdgeLabelId::from_raw(hit.label_id_raw);
    let neighbor = VertexId::from(hit.neighbor_local_vertex_id);
    // An anchor on another shard has no local id: a stored edge would name it by a proxy,
    // which nothing adds yet, so the handle names no stored edge and its reads fail closed.
    let (owner_vertex_id, target) = if hit.anchor_local_vertex_id == 0 {
        (neighbor, VertexRef::tombstone())
    } else {
        (
            VertexId::from(hit.anchor_local_vertex_id),
            VertexRef::local(neighbor),
        )
    };
    EdgeHandle {
        owner_vertex_id,
        label_id,
        target,
        slot_index: hit.slot_index.into(),
    }
}

fn edge_handle_for_federated_hit(
    store: &GraphStore,
    hit: &FederatedExpandNeighbor,
) -> Result<EdgeHandle, GraphStoreError> {
    let wire = edge_handle_from_federated_hit_wire(hit);
    let anchor = VertexId::from(hit.anchor_local_vertex_id);
    let neighbor = VertexId::from(hit.neighbor_local_vertex_id);
    if hit.anchor_local_vertex_id == 0 {
        return Ok(wire);
    }
    if store.vertex_exists(anchor) {
        let at_anchor = EdgeHandle {
            owner_vertex_id: anchor,
            label_id: wire.label_id,
            target: VertexRef::local(neighbor),
            slot_index: wire.slot_index,
        };
        if store
            .find_outgoing_edge_record(at_anchor)?
            .is_some_and(|edge| edge.neighbor_vid() == neighbor)
        {
            return Ok(at_anchor);
        }
        if store.vertex_exists(neighbor) {
            let at_neighbor = EdgeHandle {
                owner_vertex_id: neighbor,
                label_id: wire.label_id,
                target: VertexRef::local(anchor),
                slot_index: wire.slot_index,
            };
            if store.find_outgoing_edge_record(at_neighbor)?.is_some() {
                return Ok(at_neighbor);
            }
        }
    }
    Ok(wire)
}

pub(crate) fn edge_binding_for_federated_expand_hit(
    store: &GraphStore,
    hit: &FederatedExpandNeighbor,
    local_shard_id: ShardId,
) -> Result<EdgeBinding, PlanQueryError> {
    if hit.shard_id == local_shard_id {
        EdgeBinding::from_federated_hit(store, hit).map_err(PlanQueryError::from)
    } else {
        Ok(EdgeBinding::from_federated_neighbor_hit(hit))
    }
}

/// Per-hop auxiliary scalar for `{edge}__hop_aux` (edge inline property bytes).
pub(crate) fn hop_aux_scalar(edge: &EdgeBinding) -> Value {
    let bytes = edge.inline_property_bytes_slice();
    if bytes.is_empty() {
        Value::Null
    } else {
        Value::Bytes(bytes.to_vec())
    }
}

/// Per-hop auxiliary group for variable-length `{edge}__hop_aux`.
pub(crate) fn hop_aux_group(edges: &[EdgeBinding]) -> Value {
    Value::List(edges.iter().map(hop_aux_scalar).collect())
}

/// Collect traversed edges for a variable-length path state, in hop order (first → last).
pub(crate) fn edge_bindings_along_var_len_path<T>(
    states: &[T],
    state_idx: usize,
    edge: impl Fn(&T) -> Option<&EdgeBinding>,
    previous: impl Fn(&T) -> Option<usize>,
) -> Arc<[EdgeBinding]> {
    let mut edges = Vec::new();
    let mut idx = state_idx;
    loop {
        let state = &states[idx];
        if let Some(e) = edge(state) {
            edges.push(e.clone());
        }
        let Some(prev) = previous(state) else {
            break;
        };
        idx = prev;
    }
    edges.reverse();
    edges.into()
}

/// Collect per-hop **near** or **far** endpoint vertices for a variable-length path.
pub(crate) fn vertices_along_var_len_path<T>(
    states: &[T],
    state_idx: usize,
    vertex_at: impl Fn(&T) -> VertexId,
    hop_taken: impl Fn(&T) -> bool,
    previous: impl Fn(&T) -> Option<usize>,
    near_endpoints: bool,
) -> Arc<[VertexId]> {
    let mut vertices = Vec::new();
    let mut idx = state_idx;
    loop {
        let state = &states[idx];
        if hop_taken(state) {
            let Some(prev) = previous(state) else {
                break;
            };
            let v = if near_endpoints {
                vertex_at(&states[prev])
            } else {
                vertex_at(state)
            };
            vertices.push(v);
            idx = prev;
        } else {
            let Some(prev) = previous(state) else {
                break;
            };
            idx = prev;
        }
    }
    vertices.reverse();
    vertices.into()
}

pub(crate) fn vertex_group_element_at_index(vertices: &[VertexId], index: i64) -> Option<VertexId> {
    if vertices.is_empty() {
        return None;
    }
    let len = vertices.len() as i64;
    let idx = if index < 0 { len + index } else { index };
    usize::try_from(idx)
        .ok()
        .and_then(|i| vertices.get(i))
        .copied()
}

/// Resolve a list index for an edge group (`0` / `-1` supported).
pub(crate) fn path_group_element_at_index(
    paths: &[super::path::PathBinding],
    index: i64,
) -> Option<&super::path::PathBinding> {
    if paths.is_empty() {
        return None;
    }
    let len = paths.len() as i64;
    let idx = if index < 0 { len + index } else { index };
    usize::try_from(idx).ok().and_then(|i| paths.get(i))
}

pub(crate) fn edge_group_element_at_index(
    edges: &[EdgeBinding],
    index: i64,
) -> Option<&EdgeBinding> {
    if edges.is_empty() {
        return None;
    }
    let len = edges.len() as i64;
    let idx = if index < 0 { len + index } else { index };
    usize::try_from(idx).ok().and_then(|i| edges.get(i))
}
#[cfg(test)]
mod tests {
    use super::super::test_support::*;

    #[test]
    fn reverse_expand_binding_resolves_forward_edge_inline_property_and_owner() {
        let store = GraphStore::new();
        let a = store.insert_vertex().expect("a");
        let b = store.insert_vertex().expect("b");
        let label_id = crate::test_labels::edge_label_id_for_name("RevExpandWgt");
        crate::test_labels::install_test_edge_inline_property_profile(
            label_id,
            gleaph_graph_kernel::entry::EdgeInlinePropertyProfile {
                byte_width: 2,
                encoding: gleaph_graph_kernel::entry::EdgeInlinePropertyEncoding::RawU16,
            },
        );
        store
            .insert_directed_edge_with_inline_property_bytes(
                a,
                b,
                Some(label_id),
                &42u16.to_le_bytes(),
            )
            .expect("edge");

        let in_edge = store.directed_in_edges(b).expect("in edges")[0].clone();
        let binding = edge_binding_for_expand(&store, b, EdgeDirection::PointingLeft, in_edge)
            .expect("binding");
        assert_eq!(binding.handle.owner_vertex_id, a);
        assert_eq!(binding.inline_property_bytes_slice(), &[42, 0]);

        let profile =
            crate::edge_inline_property_schema::lookup_edge_inline_property_profile(label_id);
        let decoder = profile.prepare().expect("prepare decoder");
        let decoded = gleaph_graph_kernel::entry::decode_edge_inline_property(
            &decoder,
            binding.inline_property_bytes_slice(),
        )
        .expect("decode inline property");
        assert_eq!(
            decoded,
            gleaph_graph_kernel::entry::DecodedEdgeInlinePropertyBytes::U16(42)
        );
    }
}
