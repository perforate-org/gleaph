//! The edges of an ordered batch, and their validation before any of them is written.

use std::collections::BTreeSet;

use gleaph_graph_kernel::entry::{EdgeDirectedness, EdgeLabelId, PropertyId, VertexId};
use gleaph_graph_kernel::federation::GlobalVertexId;
use gleaph_graph_kernel::plan_exec::OrderedEdgeTargetV1;
use leaph_gql::{Value, ValueBinaryError};

use super::GraphStore;
use super::store::helpers::{edge_storage_label, lara_label};
use super::topology::insert::{EdgeEnds, NewEdge};
use crate::edge_inline_property_schema::lookup_edge_inline_property_profile;
use crate::edge_inline_property_schema::resolved_edge_label_with;

/// One edge of an ordered batch.
///
/// Initial sidecar properties are keyed by `PropertyId`; their order is not semantic and
/// duplicate ids are rejected before the batch write.
#[derive(Clone, Debug, PartialEq)]
pub struct BatchEdgeInput {
    /// Source endpoint. For undirected edges this is endpoint A.
    pub source_vertex_id: VertexId,
    /// Destination endpoint. For undirected edges this is endpoint B.
    pub target: BatchEdgeTarget,
    /// Optional catalog label. `None` means the default unlabeled edge.
    pub catalog_label: Option<EdgeLabelId>,
    /// Whether the edge is directed (`source -> target`) or undirected.
    pub directed: bool,
    /// Fixed-width inline property bytes. Must match the label profile width.
    pub inline_property_bytes: Vec<u8>,
    /// Initial non-inline edge properties owned by the canonical forward row.
    pub initial_edge_properties: Vec<(PropertyId, Value)>,
}

impl BatchEdgeInput {
    /// The edge as the topology store takes it, without its properties, when both its ends are
    /// here.
    pub(crate) fn between_local(&self) -> Option<NewEdge<'_>> {
        let BatchEdgeTarget::Local(target) = self.target else {
            return None;
        };
        let source = self.source_vertex_id;
        let (ends, directedness) = if self.directed {
            (
                EdgeEnds::Directed { source, target },
                EdgeDirectedness::Directed,
            )
        } else {
            (
                EdgeEnds::Undirected {
                    a: source,
                    b: target,
                },
                EdgeDirectedness::Undirected,
            )
        };
        Some(NewEdge {
            ends,
            label: lara_label(edge_storage_label(self.catalog_label, directedness)),
            value: &self.inline_property_bytes,
        })
    }
}

/// The destination of a batch edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchEdgeTarget {
    /// A vertex of this shard.
    Local(VertexId),
    /// A vertex of another shard (ADR 0161): the edge is written as its home copy here, with the
    /// mirror copy that shard owes pinned for the Router.
    Remote(GlobalVertexId),
}

impl From<OrderedEdgeTargetV1> for BatchEdgeTarget {
    fn from(target: OrderedEdgeTargetV1) -> Self {
        match target {
            OrderedEdgeTargetV1::Local(local) => Self::Local(local.into()),
            OrderedEdgeTargetV1::Remote(remote) => Self::Remote(remote),
        }
    }
}

/// Why an ordered batch of edges is refused before any of them is written.
#[derive(Debug)]
pub enum BatchPlacementError {
    /// A referenced vertex does not exist or is not live.
    VertexNotLive(VertexId),
    /// An edge label id is not catalog-allocatable.
    InvalidEdgeLabelId(EdgeLabelId),
    /// Inline inline property byte width does not match the label profile.
    InlinePropertyBytesWidthMismatch {
        label: Option<EdgeLabelId>,
        expected: usize,
        actual: usize,
    },
    /// A logical ordinal overflowed the bounded chunk capacity.
    OrdinalOverflow,
    /// An initial sidecar property id is reserved and cannot be persisted.
    InvalidInitialPropertyId(PropertyId),
    /// An initial sidecar property value cannot be persisted.
    InvalidInitialPropertyValue {
        property_id: PropertyId,
        error: ValueBinaryError,
    },
    /// An item contains the same initial sidecar property id more than once.
    DuplicateInitialPropertyId {
        logical_ordinal: u32,
        property_id: PropertyId,
    },
    /// An initial sidecar property duplicates the label's inline property.
    InitialPropertyConflictsWithInline {
        logical_ordinal: u32,
        property_id: PropertyId,
    },
}

impl std::fmt::Display for BatchPlacementError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::VertexNotLive(vid) => write!(f, "vertex {vid:?} is not live"),
            Self::InvalidEdgeLabelId(id) => write!(f, "invalid edge label id {id:?}"),
            Self::InlinePropertyBytesWidthMismatch {
                label,
                expected,
                actual,
            } => {
                write!(
                    f,
                    "inline property byte width mismatch for label {label:?}: expected {expected}, actual {actual}"
                )
            }
            Self::OrdinalOverflow => write!(f, "batch logical ordinal overflow"),
            Self::InvalidInitialPropertyId(id) => {
                write!(f, "initial property id {} is reserved", id.raw())
            }
            Self::InvalidInitialPropertyValue { property_id, error } => write!(
                f,
                "initial property {} has an invalid value: {error}",
                property_id.raw()
            ),
            Self::DuplicateInitialPropertyId {
                logical_ordinal,
                property_id,
            } => write!(
                f,
                "logical ordinal {logical_ordinal} repeats initial property id {}",
                property_id.raw()
            ),
            Self::InitialPropertyConflictsWithInline {
                logical_ordinal,
                property_id,
            } => write!(
                f,
                "logical ordinal {logical_ordinal} repeats inline property id {}",
                property_id.raw()
            ),
        }
    }
}

impl std::error::Error for BatchPlacementError {}

impl GraphStore {
    /// Checks everything about `edges` that writing them needs, and writes nothing.
    pub(crate) fn validate_batch_edges(
        &self,
        edges: &[BatchEdgeInput],
    ) -> Result<(), BatchPlacementError> {
        #[cfg(feature = "canbench")]
        let _scope = canbench_rs::bench_scope("ordered_batch_validate");
        let mut widths = LabelWidths::default();
        for edge in edges {
            // A remote end is its own shard's to check.
            let local_target = match edge.target {
                BatchEdgeTarget::Local(target) => Some(target),
                BatchEdgeTarget::Remote(_) => None,
            };
            for vertex in std::iter::once(edge.source_vertex_id).chain(local_target) {
                if !self.is_vertex_live(vertex) {
                    return Err(BatchPlacementError::VertexNotLive(vertex));
                }
            }
            let expected = widths.of(edge.catalog_label)?;
            let actual = edge.inline_property_bytes.len();
            if actual != expected {
                return Err(BatchPlacementError::InlinePropertyBytesWidthMismatch {
                    label: edge.catalog_label,
                    expected,
                    actual,
                });
            }
        }
        Self::validate_batch_initial_edge_properties(edges)
    }

    fn validate_batch_initial_edge_properties(
        edges: &[BatchEdgeInput],
    ) -> Result<(), BatchPlacementError> {
        for (logical_ordinal, edge) in edges.iter().enumerate() {
            if edge.initial_edge_properties.is_empty() {
                continue;
            }
            let logical_ordinal =
                u32::try_from(logical_ordinal).map_err(|_| BatchPlacementError::OrdinalOverflow)?;
            let mut property_ids = BTreeSet::new();
            for (property_id, value) in &edge.initial_edge_properties {
                if !property_ids.insert(*property_id) {
                    return Err(BatchPlacementError::DuplicateInitialPropertyId {
                        logical_ordinal,
                        property_id: *property_id,
                    });
                }
                crate::property::ensure_property_id(*property_id)
                    .map_err(|_| BatchPlacementError::InvalidInitialPropertyId(*property_id))?;
                crate::property::ensure_persistable(value).map_err(|error| {
                    BatchPlacementError::InvalidInitialPropertyValue {
                        property_id: *property_id,
                        error,
                    }
                })?;
                if edge
                    .catalog_label
                    .and_then(|label| resolved_edge_label_with(None, label))
                    .and_then(|label| label.inline_property_id())
                    == Some(*property_id)
                {
                    return Err(BatchPlacementError::InitialPropertyConflictsWithInline {
                        logical_ordinal,
                        property_id: *property_id,
                    });
                }
            }
        }
        Ok(())
    }
}

/// The bytes each label's inline values take. A batch's edges come in runs of one label, so the
/// last label's answer is kept.
#[derive(Default)]
pub(crate) struct LabelWidths {
    last: Option<(Option<EdgeLabelId>, usize)>,
}

impl LabelWidths {
    /// The width `label`'s values have.
    pub(crate) fn of(&mut self, label: Option<EdgeLabelId>) -> Result<usize, BatchPlacementError> {
        if let Some((last, width)) = self.last
            && last == label
        {
            return Ok(width);
        }
        if GraphStore::validate_catalog_edge_label(label).is_err() {
            return Err(BatchPlacementError::InvalidEdgeLabelId(
                label.unwrap_or_default(),
            ));
        }
        let width = label.map_or(0, |label| {
            usize::from(lookup_edge_inline_property_profile(label).required_byte_width())
        });
        self.last = Some((label, width));
        Ok(width)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_labels::{edge_label_id_for_name, install_test_edge_inline_property_profile};
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};

    fn fresh_store() -> GraphStore {
        GraphStore::new()
    }

    fn make_vertices(store: &GraphStore, n: u32) -> Vec<VertexId> {
        (0..n)
            .map(|_| store.insert_vertex().expect("vertex"))
            .collect()
    }

    fn input(
        source: VertexId,
        target: VertexId,
        label: Option<EdgeLabelId>,
        directed: bool,
        bytes: Vec<u8>,
    ) -> BatchEdgeInput {
        BatchEdgeInput {
            source_vertex_id: source,
            target: BatchEdgeTarget::Local(target),
            catalog_label: label,
            directed,
            inline_property_bytes: bytes,
            initial_edge_properties: Vec::new(),
        }
    }

    #[test]
    fn missing_vertex_is_rejected() {
        let store = fresh_store();
        let v0 = store.insert_vertex().expect("vertex");
        let missing = VertexId::from(999);
        let label = edge_label_id_for_name("BatchMissingVertex");
        let edges = vec![input(v0, missing, Some(label), true, vec![])];
        let err = store.validate_batch_edges(&edges).expect_err("missing");
        assert!(matches!(err, BatchPlacementError::VertexNotLive(_)));
    }

    #[test]
    fn repeated_initial_property_is_rejected() {
        let store = fresh_store();
        let v = make_vertices(&store, 2);
        let property = PropertyId::from_raw(7);
        let mut repeated = input(v[0], v[1], None, true, vec![]);
        repeated.initial_edge_properties =
            vec![(property, Value::Int64(1)), (property, Value::Int64(2))];
        let edges = vec![input(v[0], v[1], None, true, vec![]), repeated];
        assert!(matches!(
            store.validate_batch_edges(&edges).expect_err("repeated"),
            BatchPlacementError::DuplicateInitialPropertyId {
                logical_ordinal: 1,
                property_id
            } if property_id == property
        ));
    }

    #[test]
    fn inline_property_width_must_match_label_profile() {
        let store = fresh_store();
        let v = make_vertices(&store, 2);
        let label = edge_label_id_for_name("BatchWidth");
        install_test_edge_inline_property_profile(
            label,
            EdgeInlinePropertyProfile {
                byte_width: 2,
                encoding: EdgeInlinePropertyEncoding::RawU16,
            },
        );
        let edges = vec![input(v[0], v[1], Some(label), true, vec![1])];
        let err = store.validate_batch_edges(&edges).expect_err("width");
        assert!(matches!(
            err,
            BatchPlacementError::InlinePropertyBytesWidthMismatch {
                expected: 2,
                actual: 1,
                ..
            }
        ));
    }
}
