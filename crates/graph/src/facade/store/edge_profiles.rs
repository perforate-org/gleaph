//! Edge inline property bytes updates (schema from router wire per ADR 0008).

use crate::facade::topology::CanonicalEdgeOccurrence;
use gleaph_graph_kernel::entry::EdgeOrientation;
use gleaph_graph_kernel::entry::{EdgeInlinePropertyProfile, EdgeLabelId};
use gleaph_graph_kernel::plan_exec::MutationId;

use super::GraphStore;
use super::error::GraphStoreError;
use super::handle::EdgeHandle;
use super::helpers::{catalog_edge_label_from_wire, validate_edge_inline_property_bytes_for_label};
use crate::facade::store::index_build_admission::{
    FencedTransition, PlannedBuildEnvelope, trap_post_fence_commit,
};
use crate::property::{
    PropertyValueChange, dispatch_property_index_ops_for_physical, inline_index_values,
};

impl GraphStore {
    /// Inline property profile the router configured for `label`, or `None` when the label
    /// stores no inline property bytes.
    #[must_use]
    pub fn edge_label_inline_property_profile(
        &self,
        label: EdgeLabelId,
    ) -> Option<EdgeInlinePropertyProfile> {
        let profile =
            crate::edge_inline_property_schema::lookup_edge_inline_property_profile(label);
        if profile.required_byte_width() == 0 {
            None
        } else {
            Some(profile)
        }
    }

    /// Updates the inline edge-inline-property-bytes bytes at `handle`.
    pub(super) fn commit_update_edge_inline_property_at_handle(
        &self,
        handle: EdgeHandle,
        inline_property_bytes: &[u8],
        mutation_id: MutationId,
    ) -> Result<(), GraphStoreError> {
        self.commit_update_edge_inline_property_at_occurrence(
            handle.occurrence(EdgeOrientation::Forward),
            inline_property_bytes,
            mutation_id,
        )
    }

    pub(super) fn commit_update_edge_inline_property_at_occurrence(
        &self,
        occurrence: CanonicalEdgeOccurrence,
        inline_property_bytes: &[u8],
        mutation_id: MutationId,
    ) -> Result<(), GraphStoreError> {
        let catalog_label = catalog_edge_label_from_wire(occurrence.label_id);
        validate_edge_inline_property_bytes_for_label(catalog_label, inline_property_bytes)?;

        let counterpart = self.counterpart_edge_occurrence(occurrence)?;
        let canonical = crate::facade::topology::counterpart::canonical_from_counterpart(
            occurrence,
            counterpart,
        );
        let canonical = EdgeHandle::of_canonical(canonical);
        let canonical_occurrence = canonical.occurrence(EdgeOrientation::Forward);

        let (edge, _) =
            self.lookup_edge_entry(canonical)?
                .ok_or(GraphStoreError::EdgeNotFound {
                    owner_vertex_id: canonical.owner_vertex_id,
                    label_id: canonical.label_id,
                    slot_index: canonical.slot_index.raw(),
                })?;
        let previous_index_values =
            inline_index_values(canonical.label_id.raw(), edge.edge_inline_property_bytes())
                .map_err(|detail| GraphStoreError::FederatedExpandPayload { detail })?;
        let new_index_values = inline_index_values(canonical.label_id.raw(), inline_property_bytes)
            .map_err(|detail| GraphStoreError::FederatedExpandPayload { detail })?;

        let mut transitions = Vec::new();
        for (membership, property_id, previous) in &previous_index_values {
            let next = new_index_values
                .iter()
                .find(|(next_membership, next_id, _)| {
                    *next_membership == *membership && *next_id == *property_id
                })
                .map(|(_, _, value)| value);
            transitions.push(FencedTransition {
                property_id: *property_id,
                prev: Some(previous),
                new: next,
                membership: *membership,
            });
        }
        let planned: Vec<PlannedBuildEnvelope> = self.plan_index_build_admission(transitions)?;
        if !planned.is_empty() {
            self.commit_index_build_admission(
                mutation_id,
                self.edge_subject_for_handle(canonical)?,
                planned,
            );
        }

        // The fence commit (or the canonical update that follows) is the first stable write of
        // this mutation, so no recoverable error may be returned past this point: the IC would
        // keep the reserved outbox admission while skipping the canonical inline update. The
        // canonical handle and its counterpart were resolved live above; a trap rolls the whole
        // message back instead of exposing canonical state without its build-DML.
        // The store writes the value into both halves in one call, so no path here can leave one
        // half updated and the other stale.
        let moves = crate::facade::topology::change::write_value(
            canonical_occurrence,
            inline_property_bytes,
        )
        .map_err(GraphStoreError::from)
        .unwrap_or_else(trap_post_fence_commit)
        .unwrap_or_else(|| {
            trap_post_fence_commit(GraphStoreError::EdgeNotFound {
                owner_vertex_id: canonical.owner_vertex_id,
                label_id: canonical.label_id,
                slot_index: canonical.slot_index.raw(),
            })
        });

        for (membership, property_id, previous) in previous_index_values {
            let next = new_index_values
                .iter()
                .find(|(next_membership, next_id, _)| {
                    *next_membership == membership && *next_id == property_id
                })
                .map(|(_, _, value)| value);
            dispatch_property_index_ops_for_physical(
                PropertyValueChange::edge(
                    canonical.property_edge(),
                    property_id,
                    Some(&previous),
                    next,
                ),
                membership,
            );
        }
        // The new value may give the edge another rank among its parallel edges: its postings
        // and sidecars, now at the old rank, follow it.
        Self::apply_slot_moves(moves, mutation_id).unwrap_or_else(trap_post_fence_commit);

        Ok(())
    }
}
