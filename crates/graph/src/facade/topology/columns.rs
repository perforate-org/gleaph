//! Vertex columns: one fixed-width value per vertex for the vertices given one, held in
//! lara-graph's node columns. The bytes are opaque here; `facade::stable::vertex_columns` says
//! which property a column holds and how its values are encoded.

use core::ops::ControlFlow;

use gleaph_graph_kernel::entry::VertexId;
use lara_graph::{Column, NodeId, Width};

use super::{TopologyError, node, vertex_of, with_graph, with_graph_mut};

/// A vertex column of the store.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct VertexColumn(u16);

impl VertexColumn {
    pub(crate) const fn new(raw: u16) -> Self {
        Self(raw)
    }

    pub(crate) const fn get(self) -> u16 {
        self.0
    }

    const fn column(self) -> Column {
        Column::new(self.0)
    }
}

/// Declares `column` with values of `width` bytes; the same width again changes nothing.
pub(crate) fn declare(column: VertexColumn, width: u16) -> Result<(), TopologyError> {
    let width = Width::new(width).ok_or(TopologyError::ColumnWidth {
        column: column.get(),
        width,
    })?;
    with_graph_mut(|graph| {
        graph
            .declare_column(column.column(), width)
            .map_err(|error| TopologyError::from_store(graph, error))
    })
}

/// Fills `out` (the column's width long) with `vertex`'s value; whether it has one.
pub(crate) fn read(
    vertex: VertexId,
    column: VertexColumn,
    out: &mut [u8],
) -> Result<bool, TopologyError> {
    with_graph(|graph| {
        graph
            .node_value(node(vertex), column.column(), out)
            .map_err(|error| TopologyError::from_store(graph, error))
    })
}

/// Calls `f` with each of `vertices` that has a value in `column`, in their order: [`read`] over
/// many vertices, reading each block of the column's cells and bitmaps once for all of them.
/// Nothing is visited when any vertex is unknown.
pub(crate) fn read_each(
    column: VertexColumn,
    vertices: &[VertexId],
    mut f: impl FnMut(VertexId, &[u8]),
) -> Result<(), TopologyError> {
    let nodes: Vec<NodeId> = vertices.iter().map(|&vertex| node(vertex)).collect();
    with_graph(|graph| {
        graph
            .read_batch()
            .node_values_each(column.column(), &nodes, |v, bytes| {
                f(vertex_of(v), bytes);
                ControlFlow::<()>::Continue(())
            })
            .map(|_| ())
            .map_err(|error| TopologyError::from_store(graph, error))
    })
}

/// Gives `vertex` the value `bytes`.
pub(crate) fn write(
    vertex: VertexId,
    column: VertexColumn,
    bytes: &[u8],
) -> Result<(), TopologyError> {
    with_graph_mut(|graph| {
        graph
            .set_node_value(node(vertex), column.column(), bytes)
            .map_err(|error| TopologyError::from_store(graph, error))
    })
}

/// Clears `vertex`'s value; whether it had one.
pub(crate) fn clear(vertex: VertexId, column: VertexColumn) -> Result<bool, TopologyError> {
    with_graph_mut(|graph| {
        graph
            .clear_node_value(node(vertex), column.column())
            .map_err(|error| TopologyError::from_store(graph, error))
    })
}

/// Calls `f` with each vertex after `after` that has a value in `column`, ascending, until it
/// breaks.
pub(crate) fn visit<B>(
    column: VertexColumn,
    after: Option<VertexId>,
    mut f: impl FnMut(VertexId, &[u8]) -> ControlFlow<B>,
) -> Result<Option<B>, TopologyError> {
    with_graph(|graph| {
        graph
            .visit_node_values(column.column(), after.map(node), |v, bytes| {
                f(vertex_of(v), bytes)
            })
            .map_err(|error| TopologyError::from_store(graph, error))
    })
}

/// Calls `f` with each vertex whose value in `column` is within `bounds` (each the column's
/// width), ascending; lara-graph skips the blocks whose smallest and largest value leave them out.
pub(crate) fn visit_in(
    column: VertexColumn,
    bounds: (core::ops::Bound<&[u8]>, core::ops::Bound<&[u8]>),
    mut f: impl FnMut(VertexId),
) -> Result<(), TopologyError> {
    with_graph(|graph| {
        graph
            .visit_node_values_in(column.column(), None, bounds, |v, _| {
                f(vertex_of(v));
                ControlFlow::<()>::Continue(())
            })
            .map(|_| ())
            .map_err(|error| TopologyError::from_store(graph, error))
    })
}
