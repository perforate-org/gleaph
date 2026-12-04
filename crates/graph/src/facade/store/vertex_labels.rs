//! `GraphStore` `vertex_labels` implementation.

use super::super::stable::vertex_labels::VertexLabelStore;
use super::error::GraphStoreError;
use gleaph_gql::Value;
use gleaph_graph_kernel::entry::VertexId;
use gleaph_graph_kernel::entry::VertexLabelId;
use gleaph_graph_kernel::plan_exec::{MutationId, ResolvedLabelTable};

use super::GraphStore;

/// Posting keys read per re-entry of the label store by [`GraphStore::vertices_with_label`].
const LABEL_POSTING_PAGE: usize = 256;

impl GraphStore {
    /// The vertex's labels, ascending; empty for an unlabeled or unknown vertex.
    #[must_use]
    pub fn vertex_labels(&self, vertex_id: VertexId) -> Vec<VertexLabelId> {
        VertexLabelStore::labels_for(vertex_id)
    }

    pub(crate) fn vertex_label_gql_list(
        &self,
        vertex_id: VertexId,
        resolved_labels: Option<&ResolvedLabelTable>,
    ) -> Vec<Value> {
        VertexLabelStore::labels_for(vertex_id)
            .into_iter()
            .map(|label| {
                resolved_labels
                    .and_then(|labels| {
                        labels
                            .vertex
                            .iter()
                            .find(|entry| entry.id == label)
                            .map(|entry| Value::Text(entry.name.clone()))
                    })
                    .unwrap_or_else(|| Value::Uint64(u64::from(label.raw())))
            })
            .collect()
    }

    pub(crate) fn vertex_has_any_label(&self, vertex_id: VertexId) -> bool {
        !VertexLabelStore::labels_for(vertex_id).is_empty()
    }

    /// Whether the vertex carries `label_id`; `false` for an unknown vertex.
    #[must_use]
    pub fn vertex_has_label(&self, vertex_id: VertexId, label_id: VertexLabelId) -> bool {
        VertexLabelStore::has_label(vertex_id, label_id)
    }

    /// Every vertex carrying `label_id`, in ascending id order, read lazily from the label
    /// postings a page at a time so a caller that stops early reads no further.
    pub(crate) fn vertices_with_label(
        &self,
        label_id: VertexLabelId,
    ) -> impl Iterator<Item = VertexId> + use<> {
        let mut page = Vec::with_capacity(LABEL_POSTING_PAGE);
        let mut next = Some(0u32);
        let mut cursor = 0usize;
        std::iter::from_fn(move || {
            if cursor == page.len() {
                let from = next?;
                page.clear();
                cursor = 0;
                next = VertexLabelStore::vertices_with_label(
                    label_id,
                    from,
                    LABEL_POSTING_PAGE,
                    &mut page,
                );
            }
            let vertex_id = page.get(cursor).copied()?;
            cursor += 1;
            Some(vertex_id)
        })
    }

    /// Replace the vertex's label set with `labels` (deduplicated and sorted).
    ///
    /// # Errors
    ///
    /// Returns [`GraphStoreError::Graph`] when the vertex does not exist,
    /// [`GraphStoreError::VertexTombstoned`] when it is deleted or being deleted,
    /// [`GraphStoreError::VertexLabel`] for a reserved label id, and an index-admission error when
    /// an in-flight index build rejects the change.
    pub fn set_vertex_labels(
        &self,
        vertex_id: VertexId,
        labels: impl IntoIterator<Item = VertexLabelId>,
    ) -> Result<(), GraphStoreError> {
        self.set_vertex_labels_with_mutation_id(vertex_id, labels, 0.into())
    }

    /// Add `label` to the vertex's label set; adding a label it already has changes nothing.
    ///
    /// # Errors
    ///
    /// Returns [`GraphStoreError::Graph`] when the vertex does not exist,
    /// [`GraphStoreError::VertexTombstoned`] when it is deleted or being deleted,
    /// [`GraphStoreError::VertexLabel`] for a reserved label id, and an index-admission error when
    /// an in-flight index build rejects the change.
    pub fn add_vertex_label(
        &self,
        vertex_id: VertexId,
        label: VertexLabelId,
    ) -> Result<(), GraphStoreError> {
        self.add_vertex_label_with_mutation_id(vertex_id, label, 0.into())
    }

    /// Remove `label` from the vertex's label set; removing an absent label changes nothing.
    ///
    /// # Errors
    ///
    /// Returns [`GraphStoreError::Graph`] when the vertex does not exist,
    /// [`GraphStoreError::VertexTombstoned`] when it is deleted or being deleted,
    /// [`GraphStoreError::VertexLabel`] for a reserved label id, and an index-admission error when
    /// an in-flight index build rejects the change.
    pub fn remove_vertex_label(
        &self,
        vertex_id: VertexId,
        label: VertexLabelId,
    ) -> Result<(), GraphStoreError> {
        self.remove_vertex_label_with_mutation_id(vertex_id, label, 0.into())
    }

    pub(crate) fn set_vertex_labels_with_mutation_id(
        &self,
        vertex_id: VertexId,
        labels: impl IntoIterator<Item = VertexLabelId>,
        mutation_id: MutationId,
    ) -> Result<(), GraphStoreError> {
        self.apply_vertex_label_transition(vertex_id, labels, mutation_id)
    }

    pub(crate) fn add_vertex_label_with_mutation_id(
        &self,
        vertex_id: VertexId,
        label: VertexLabelId,
        mutation_id: MutationId,
    ) -> Result<(), GraphStoreError> {
        let mut labels = self.vertex_labels(vertex_id);
        labels.push(label);
        self.apply_vertex_label_transition(vertex_id, labels, mutation_id)
    }

    pub(crate) fn remove_vertex_label_with_mutation_id(
        &self,
        vertex_id: VertexId,
        label: VertexLabelId,
        mutation_id: MutationId,
    ) -> Result<(), GraphStoreError> {
        let labels = self
            .vertex_labels(vertex_id)
            .into_iter()
            .filter(|current| *current != label);
        self.apply_vertex_label_transition(vertex_id, labels, mutation_id)
    }
}
