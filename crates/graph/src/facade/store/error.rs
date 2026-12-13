//! Graph store error type and conversions.

use super::super::{PropertyCatalogError, VertexLabelStoreError, VertexPropertyStoreError};
use crate::facade::topology::{CounterpartLookupError, TopologyError};
use gleaph_graph_kernel::canonical_export::CanonicalExportError;
use gleaph_graph_kernel::entry::{EdgeLabelId, PropertyId};
use gleaph_graph_kernel::entry::{TaggedEdgeLabelId, VertexId};
use std::fmt;

/// Why a [`GraphStore`](super::GraphStore) read or write failed.
#[derive(Debug)]
pub enum GraphStoreError {
    /// The topology store (vertices, edge buckets) refused the operation.
    Graph(TopologyError),
    /// The property-name catalog refused a lookup or insert.
    PropertyCatalog(PropertyCatalogError),
    /// A vertex label write was refused.
    VertexLabel(VertexLabelStoreError),
    /// A vertex or edge property write was refused (reserved id or unpersistable value).
    PropertyValue(VertexPropertyStoreError),
    /// `DELETE` vertex without `DETACH` while the vertex still has incident edges.
    VertexNotDetached {
        /// The vertex that still has edges.
        vertex_id: VertexId,
    },
    /// No outgoing edge record matches the handle on the owner's forward row.
    EdgeNotFound {
        /// Owner vertex of the handle.
        owner_vertex_id: VertexId,
        /// Wire label bucket of the handle.
        label_id: TaggedEdgeLabelId,
        /// Logical slot within the bucket.
        slot_index: u32,
    },
    /// Edge label id is outside the inline edge band `0x0001..=0x3FFF`.
    InvalidEdgeLabelId(EdgeLabelId),
    /// Edge inline property byte width is not supported by labeled edge-inline-property-bytes storage.
    InvalidEdgeInlinePropertyBytesWidth(usize),
    /// Stored edge-inline-property-bytes bytes do not match the catalog label's configured width.
    EdgeInlinePropertyBytesWidthMismatch {
        /// Catalog label, or `None` for unlabeled edges.
        label: Option<EdgeLabelId>,
        /// Byte width the label is configured for.
        expected: usize,
        /// Byte width supplied.
        actual: usize,
    },
    /// The remote end of a remote edge (ADR 0161) is a vertex of this shard.
    RemoteEndOnThisShard(gleaph_graph_kernel::federation::GlobalVertexId),
    /// Properties were given to the mirror copy of a remote edge, which carries none.
    MirrorEdgeProperties,
    /// A request named the mirror copy of a remote edge to delete; the edge's home shard deletes
    /// it, and the mirror follows.
    MirrorEdgeDelete,
    /// A remote-edge copy sent to this shard is not a mirror copy of an edge between one of its
    /// vertices and one of the sending shard's.
    RemoteCopyMisaddressed,
    /// Federated expand returned or attempted to send invalid edge-inline-property-bytes bytes.
    FederatedExpandPayload {
        /// Human-readable decode or encode failure.
        detail: String,
    },
    /// Shard-local CSR row is tombstoned.
    VertexTombstoned,
    /// One vertex item repeats an initial property id.
    DuplicateBulkVertexProperty {
        /// Zero-based position of the vertex item in the request.
        vertex_ordinal: usize,
        /// The repeated property id.
        property_id: PropertyId,
    },
    /// `CounterpartScan` failed to resolve the canonical edge occurrence.
    CounterpartLookup(CounterpartLookupError),
    /// A Building/Sealing index DML failed its Graph-owned phase, epoch, namespace, or capacity
    /// admission before canonical storage mutation.
    IndexBuildAdmission(CanonicalExportError),
    /// The property already keeps its values in a vertex column of another scalar type.
    VertexColumnConflict {
        /// The property declared again.
        property_id: PropertyId,
    },
    /// Every vertex column number is taken.
    VertexColumnsExhausted,
}

impl fmt::Display for GraphStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Graph(err) => write!(f, "{err}"),
            Self::PropertyCatalog(err) => write!(f, "{err}"),
            Self::VertexLabel(err) => write!(f, "{err}"),
            Self::PropertyValue(err) => write!(f, "{err}"),
            Self::VertexNotDetached { vertex_id } => write!(
                f,
                "cannot delete vertex {vertex_id:?} without DETACH while it still has incident edges"
            ),
            Self::EdgeNotFound {
                owner_vertex_id,
                label_id,
                slot_index,
            } => write!(
                f,
                "no edge record for owner {owner_vertex_id:?}, label {label_id:?}, slot {slot_index}"
            ),
            Self::InvalidEdgeLabelId(id) => write!(
                f,
                "edge label id {} is not a catalog edge label (MSB clear, non-zero)",
                id.raw()
            ),
            Self::InvalidEdgeInlinePropertyBytesWidth(width) => {
                write!(
                    f,
                    "edge inline property byte width {width} is not supported"
                )
            }
            Self::EdgeInlinePropertyBytesWidthMismatch {
                label,
                expected,
                actual,
            } => match label {
                Some(id) => write!(
                    f,
                    "edge label {} expects {expected} value bytes, got {actual}",
                    id.raw()
                ),
                None => write!(
                    f,
                    "unlabeled edges expect {expected} value bytes, got {actual}"
                ),
            },
            Self::RemoteEndOnThisShard(remote) => {
                write!(f, "remote edge end {remote:?} is a vertex of this shard")
            }
            Self::MirrorEdgeProperties => {
                write!(f, "the mirror copy of a remote edge carries no properties")
            }
            Self::MirrorEdgeDelete => {
                write!(
                    f,
                    "the mirror copy of a remote edge is deleted through its home shard"
                )
            }
            Self::RemoteCopyMisaddressed => {
                write!(
                    f,
                    "the remote-edge copy is not a mirror copy owed by this shard"
                )
            }
            Self::FederatedExpandPayload { detail } => {
                write!(
                    f,
                    "invalid federated expand edge inline property bytes: {detail}"
                )
            }
            Self::VertexTombstoned => write!(f, "vertex row is tombstoned on this shard"),
            Self::DuplicateBulkVertexProperty {
                vertex_ordinal,
                property_id,
            } => write!(
                f,
                "bulk vertex item {vertex_ordinal} repeats property id {}",
                property_id.raw()
            ),
            Self::CounterpartLookup(err) => {
                write!(f, "edge counterpart lookup failed: {err}")
            }
            Self::IndexBuildAdmission(detail) => {
                write!(f, "index build DML admission failed: {detail}")
            }
            Self::VertexColumnConflict { property_id } => write!(
                f,
                "property {} already has a vertex column of another type",
                property_id.raw()
            ),
            Self::VertexColumnsExhausted => write!(f, "every vertex column number is taken"),
        }
    }
}

impl std::error::Error for GraphStoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Graph(err) => Some(err),
            Self::PropertyCatalog(err) => Some(err),
            Self::VertexLabel(err) => Some(err),
            Self::PropertyValue(err) => Some(err),
            Self::CounterpartLookup(err) => Some(err),
            Self::VertexNotDetached { .. }
            | Self::EdgeNotFound { .. }
            | Self::InvalidEdgeLabelId(_)
            | Self::InvalidEdgeInlinePropertyBytesWidth(_)
            | Self::EdgeInlinePropertyBytesWidthMismatch { .. }
            | Self::RemoteEndOnThisShard(_)
            | Self::MirrorEdgeProperties
            | Self::MirrorEdgeDelete
            | Self::RemoteCopyMisaddressed
            | Self::FederatedExpandPayload { .. }
            | Self::VertexTombstoned => None,
            Self::IndexBuildAdmission(error) => Some(error),
            Self::DuplicateBulkVertexProperty { .. }
            | Self::VertexColumnConflict { .. }
            | Self::VertexColumnsExhausted => None,
        }
    }
}

impl From<TopologyError> for GraphStoreError {
    fn from(value: TopologyError) -> Self {
        Self::Graph(value)
    }
}

impl From<PropertyCatalogError> for GraphStoreError {
    fn from(value: PropertyCatalogError) -> Self {
        Self::PropertyCatalog(value)
    }
}

impl From<VertexLabelStoreError> for GraphStoreError {
    fn from(value: VertexLabelStoreError) -> Self {
        Self::VertexLabel(value)
    }
}

impl From<VertexPropertyStoreError> for GraphStoreError {
    fn from(value: VertexPropertyStoreError) -> Self {
        Self::PropertyValue(value)
    }
}

impl From<CounterpartLookupError> for GraphStoreError {
    fn from(value: CounterpartLookupError) -> Self {
        Self::CounterpartLookup(value)
    }
}

impl From<crate::facade::stable::vertex_columns::ColumnDeclarationError> for GraphStoreError {
    fn from(value: crate::facade::stable::vertex_columns::ColumnDeclarationError) -> Self {
        use crate::facade::stable::vertex_columns::ColumnDeclarationError;
        match value {
            ColumnDeclarationError::Conflict { property } => Self::VertexColumnConflict {
                property_id: property,
            },
            ColumnDeclarationError::Exhausted => Self::VertexColumnsExhausted,
        }
    }
}
