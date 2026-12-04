//! `GraphStore` `delete` implementation.

use gleaph_graph_kernel::entry::VertexId;

use super::GraphStore;
use super::error::GraphStoreError;
use super::handle::EdgeHandle;

impl GraphStore {
    /// Delete a vertex that has no incident edges (GQL `DELETE` without `DETACH`).
    ///
    /// # Errors
    ///
    /// Returns [`GraphStoreError::VertexTombstoned`] when the vertex is not live,
    /// [`GraphStoreError::VertexNotDetached`] when it still has incident edges, and
    /// [`GraphStoreError::Graph`] or an index-admission error from the pre-write checks.
    pub fn delete_vertex(&self, vertex_id: VertexId) -> Result<(), GraphStoreError> {
        self.commit_delete_detached_vertex(vertex_id, 0.into())
    }

    /// Delete a vertex together with all its incident edges (GQL `DETACH DELETE`).
    ///
    /// # Errors
    ///
    /// Returns [`GraphStoreError::VertexTombstoned`] when the vertex is not live, and
    /// [`GraphStoreError::Graph`] or an index-admission error from the pre-write checks.
    pub fn detach_delete_vertex(&self, vertex_id: VertexId) -> Result<(), GraphStoreError> {
        self.commit_detach_delete_vertex(vertex_id, 0.into())
    }

    /// Delete the edge that `handle` names, with its inline and sidecar properties.
    ///
    /// # Errors
    ///
    /// Returns [`GraphStoreError::EdgeNotFound`] when no edge record matches the handle,
    /// [`GraphStoreError::Graph`] when the handle or its owner vertex is invalid, and
    /// [`GraphStoreError::FederatedExpandPayload`] when the stored inline bytes cannot be decoded.
    pub fn delete_edge_by_handle(&self, handle: EdgeHandle) -> Result<(), GraphStoreError> {
        self.commit_delete_edge_by_handle(handle, 0.into())
    }

    /// Delete a vertex under an explicit canonical mutation identity for the fence.
    pub(crate) fn delete_vertex_with_mutation_id(
        &self,
        vertex_id: VertexId,
        mutation_id: gleaph_graph_kernel::plan_exec::MutationId,
    ) -> Result<(), GraphStoreError> {
        self.commit_delete_detached_vertex(vertex_id, mutation_id)
    }

    /// Detach-delete a vertex under an explicit canonical mutation identity for the fence.
    pub(crate) fn detach_delete_vertex_with_mutation_id(
        &self,
        vertex_id: VertexId,
        mutation_id: gleaph_graph_kernel::plan_exec::MutationId,
    ) -> Result<(), GraphStoreError> {
        self.commit_detach_delete_vertex(vertex_id, mutation_id)
    }

    /// Delete an edge under an explicit canonical mutation identity for the fence.
    pub(crate) fn delete_edge_by_handle_with_mutation_id(
        &self,
        handle: EdgeHandle,
        mutation_id: gleaph_graph_kernel::plan_exec::MutationId,
    ) -> Result<(), GraphStoreError> {
        self.commit_delete_edge_by_handle(handle, mutation_id)
    }
}
