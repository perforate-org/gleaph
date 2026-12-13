//! What the store's operations fail with, in Gleaph's vocabulary: lara-graph's errors are mapped
//! here, so nothing outside `topology` names them.

use core::fmt;

use gleaph_graph_kernel::entry::VertexId;
use lara_graph::Error;

use super::{CanonicalEdgeOccurrence, Store};

/// A store operation's failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TopologyError {
    /// No vertex has this id: `len` vertices exist.
    VertexOutOfRange { vid: VertexId, len: u32 },
    /// The vertex is deleted.
    VertexDeleted(VertexId),
    /// The vertex is being deleted (DETACH DELETE) and takes no new edges.
    VertexDetaching(VertexId),
    /// A detach step was asked of a vertex that is not being deleted.
    VertexNotDetaching(VertexId),
    /// The vertex has the most label buckets one node can hold.
    TooManyLabelBuckets(VertexId),
    /// The label already has inline values of another width.
    WidthConflict { label: u16, declared: u16 },
    /// An edge's inline value does not have its label's width.
    WrongValueLength {
        label: u16,
        expected: u16,
        actual: usize,
    },
    /// A vertex column's width is not 1 to 8 bytes, or not the one it was declared with.
    ColumnWidth { column: u16, width: u16 },
    /// The vertex column was never declared.
    UndeclaredColumn(u16),
    /// A vertex column value does not have its column's width.
    WrongColumnValueLength {
        column: u16,
        expected: u16,
        actual: usize,
    },
    /// Stable memory could not grow.
    OutOfMemory,
    /// The store's address space is used up.
    AddressSpaceExhausted,
}

impl TopologyError {
    /// The store's `error` from an operation on `vertex_id`'s edges or labels, with the vertex
    /// count the store holds for an unknown vertex. An edge label's width errors are checked
    /// before the store is called, so they name no label here.
    pub(super) fn from_store(graph: &Store, error: Error, vertex_id: VertexId) -> Self {
        match error {
            Error::UnknownNode => Self::VertexOutOfRange {
                vid: vertex_id,
                len: u32::try_from(graph.node_count()).unwrap_or(u32::MAX),
            },
            Error::Deleted => Self::VertexDeleted(vertex_id),
            Error::Deleting => Self::VertexDetaching(vertex_id),
            Error::NotDeleting => Self::VertexNotDetaching(vertex_id),
            Error::TooManyKeys | Error::TooManyLabels | Error::BucketFull => {
                Self::TooManyLabelBuckets(vertex_id)
            }
            Error::OutOfMemory(_) => Self::OutOfMemory,
            Error::AddressSpaceExhausted | Error::NodeIdsExhausted => Self::AddressSpaceExhausted,
            Error::UndeclaredColumn => Self::UndeclaredColumn(0),
            error => unreachable!("topology checks before calling what fails with {error:?}"),
        }
    }
}

impl fmt::Display for TopologyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::VertexOutOfRange { vid, len } => {
                write!(f, "vertex {vid} is out of range ({len} vertices)")
            }
            Self::VertexDeleted(vid) => write!(f, "vertex {vid} is deleted"),
            Self::VertexDetaching(vid) => write!(f, "vertex {vid} is being deleted"),
            Self::VertexNotDetaching(vid) => write!(f, "vertex {vid} is not being deleted"),
            Self::TooManyLabelBuckets(vid) => {
                write!(
                    f,
                    "vertex {vid} has the most edge label buckets a vertex can hold"
                )
            }
            Self::WidthConflict { label, declared } => write!(
                f,
                "edge label {label} already has inline values of {declared} bytes"
            ),
            Self::WrongValueLength {
                label,
                expected,
                actual,
            } => write!(
                f,
                "edge label {label} takes inline values of {expected} bytes, not {actual}"
            ),
            Self::ColumnWidth { column, width } => {
                write!(f, "vertex column {column} cannot take {width}-byte values")
            }
            Self::UndeclaredColumn(column) => write!(f, "vertex column {column} is not declared"),
            Self::WrongColumnValueLength {
                column,
                expected,
                actual,
            } => write!(
                f,
                "vertex column {column} takes values of {expected} bytes, not {actual}"
            ),
            Self::OutOfMemory => f.write_str("stable memory could not grow"),
            Self::AddressSpaceExhausted => f.write_str("the topology store is full"),
        }
    }
}

impl std::error::Error for TopologyError {}

/// Why the other half of an edge, or its canonical half, was not found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CounterpartLookupError {
    /// The occurrence names no live edge: a hole, a position past the bucket, or no bucket.
    SourceNotFound(CanonicalEdgeOccurrence),
    /// The store read failed.
    ReadFailed(TopologyError),
}

impl fmt::Display for CounterpartLookupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SourceNotFound(edge) => write!(f, "source edge is not present: {edge:?}"),
            Self::ReadFailed(error) => write!(f, "counterpart lookup failed: {error}"),
        }
    }
}

impl std::error::Error for CounterpartLookupError {}
