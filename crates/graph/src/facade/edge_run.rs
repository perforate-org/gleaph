//! Edges of a statement held back to be written together.

use super::batch_placement::{BatchEdgeInput, BatchEdgeTarget, LabelWidths};
use super::store::rank_keepers::RankKeepers;
use super::topology::insert::insert_unranked;
use super::{GraphStore, GraphStoreError};
use std::num::NonZeroUsize;

/// The most edges worth writing at once: 64 together cost as little each as 1,024 do.
pub(crate) const EDGES_TOGETHER: NonZeroUsize = NonZeroUsize::new(64).unwrap();

/// Edges a statement inserted and nobody has read yet. Whoever holds one flushes it before
/// anything reads the graph's edges or writes one another way, and at the end of the statement.
#[derive(Default)]
#[must_use = "the edges held are lost unless flushed"]
pub(crate) struct EdgeRun {
    ranks: RankKeepers,
    widths: LabelWidths,
    held: Vec<BatchEdgeInput>,
}

impl EdgeRun {
    /// Holds `edge`, or gives it back when it must be written alone: something keeps its rank,
    /// or writing it fails, which it then does with its own error.
    ///
    /// # Errors
    ///
    /// Returns a [`GraphStoreError`] when the run was full and could not be written.
    pub(crate) fn hold(
        &mut self,
        edge: BatchEdgeInput,
    ) -> Result<Option<BatchEdgeInput>, GraphStoreError> {
        let store = GraphStore::new();
        let writable = matches!(edge.target, BatchEdgeTarget::Local(target)
            if store.is_vertex_live(edge.source_vertex_id) && store.is_vertex_live(target))
            && self
                .widths
                .of(edge.catalog_label)
                .is_ok_and(|width| width == edge.inline_property_bytes.len());
        if !writable || self.ranks.unranked(&edge).is_none() {
            return Ok(Some(edge));
        }
        self.held.push(edge);
        if self.held.len() >= EDGES_TOGETHER.get() {
            self.flush()?;
        }
        Ok(None)
    }

    /// Writes the edges held, in the order they came.
    ///
    /// # Errors
    ///
    /// Returns a [`GraphStoreError`] when the topology store refuses one; those before it stay
    /// written.
    pub(crate) fn flush(&mut self) -> Result<(), GraphStoreError> {
        if self.held.is_empty() {
            return Ok(());
        }
        let edges: Vec<_> = self
            .held
            .iter()
            .filter_map(BatchEdgeInput::between_local)
            .collect();
        insert_unranked(&edges)?;
        self.held.clear();
        Ok(())
    }
}
