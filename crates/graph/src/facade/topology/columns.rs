//! Vertex columns: one fixed-width value per vertex for the vertices given one, held in
//! lara-graph's node columns. The bytes are opaque here; `facade::stable::vertex_columns` says
//! which property a column holds and how its values are encoded.

use core::ops::ControlFlow;

use core::ops::Bound;
use gleaph_graph_kernel::entry::VertexId;

use lara_graph::low_level::{LowLevel, LowLevelMut};
use lara_graph::{Error, MAX_WIDTH, Property};

use super::{Store, TopologyError, node, vertex_of, with_graph, with_graph_mut};

/// The widest value a vertex column holds, in bytes: what the Router lets a schema declare.
const MAX_COLUMN_WIDTH: u8 = 8;

const _: () = assert!(
    gleaph_graph_kernel::entry::MAX_VERTEX_COLUMN_BYTES == MAX_COLUMN_WIDTH as usize
        && MAX_COLUMN_WIDTH <= MAX_WIDTH,
    "the Router refuses the node columns the store cannot hold"
);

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

    const fn column(self) -> Property<()> {
        Property::new(self.0)
    }
}

/// The store's `error` from an operation on `column` of `vertex`, whose value is `actual`
/// bytes.
fn column_error(
    graph: &Store,
    error: Error,
    column: VertexColumn,
    vertex: VertexId,
    actual: usize,
) -> TopologyError {
    match error {
        Error::UndeclaredColumn => TopologyError::UndeclaredColumn(column.get()),
        Error::WrongWidth | Error::ColumnWidthConflict => TopologyError::WrongColumnValueLength {
            column: column.get(),
            expected: LowLevel::new(graph)
                .column_width(column.column())
                .map_or(0, u16::from),
            actual,
        },
        error => TopologyError::from_store(graph, error, vertex),
    }
}

/// Declares `column` with values of `width` bytes; the same width again changes nothing.
pub(crate) fn declare(column: VertexColumn, width: u16) -> Result<(), TopologyError> {
    let refused = TopologyError::ColumnWidth {
        column: column.get(),
        width,
    };
    let bytes = u8::try_from(width)
        .ok()
        .filter(|bytes| (1..=MAX_COLUMN_WIDTH).contains(bytes))
        .ok_or_else(|| refused.clone())?;
    with_graph_mut(|graph| {
        LowLevelMut::new(graph)
            .declare_column(column.column(), bytes)
            .map_err(|error| match error {
                Error::WrongWidth | Error::ColumnWidthConflict => refused,
                error => TopologyError::from_store(graph, error, VertexId::from(0)),
            })
    })
}

/// Fills `out` (the column's width long) with `vertex`'s value; whether it has one.
pub(crate) fn read(
    vertex: VertexId,
    column: VertexColumn,
    out: &mut [u8],
) -> Result<bool, TopologyError> {
    with_graph(|graph| {
        LowLevel::new(graph)
            .node_value(node(vertex), column.column(), out)
            .map_err(|error| column_error(graph, error, column, vertex, out.len()))
    })
}

/// Calls `f` with each of `vertices` that has a value in `column`, in their order: [`read`] over
/// many vertices. Nothing is visited when any vertex is unknown.
pub(crate) fn read_each(
    column: VertexColumn,
    vertices: &[VertexId],
    mut f: impl FnMut(VertexId, &[u8]),
) -> Result<(), TopologyError> {
    with_graph(|graph| {
        let width = LowLevel::new(graph)
            .column_width(column.column())
            .ok_or(TopologyError::UndeclaredColumn(column.get()))?;
        let mut found = Vec::with_capacity(vertices.len());
        let mut out = [0; MAX_COLUMN_WIDTH as usize];
        let out = &mut out[..usize::from(width)];
        let mut values = Vec::new();
        for &vertex in vertices {
            if LowLevel::new(graph)
                .node_value(node(vertex), column.column(), out)
                .map_err(|error| column_error(graph, error, column, vertex, out.len()))?
            {
                found.push(vertex);
                super::append(&mut values, out);
            }
        }
        for (vertex, value) in found.into_iter().zip(values.chunks_exact(out.len())) {
            f(vertex, value);
        }
        Ok(())
    })
}

/// Gives `vertex` the value `bytes`.
pub(crate) fn write(
    vertex: VertexId,
    column: VertexColumn,
    bytes: &[u8],
) -> Result<(), TopologyError> {
    with_graph_mut(|graph| {
        LowLevelMut::new(graph)
            .set_node_value(node(vertex), column.column(), bytes)
            .map_err(|error| column_error(graph, error, column, vertex, bytes.len()))
    })
}

/// Clears `vertex`'s value; whether it had one.
pub(crate) fn clear(vertex: VertexId, column: VertexColumn) -> Result<bool, TopologyError> {
    with_graph_mut(|graph| {
        LowLevelMut::new(graph)
            .clear_node_value(node(vertex), column.column())
            .map_err(|error| column_error(graph, error, column, vertex, 0))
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
        LowLevel::new(graph)
            .visit_node_values(column.column(), after.map(node), |v, bytes| {
                f(vertex_of(v), bytes)
            })
            .map_err(|error| column_error(graph, error, column, VertexId::from(0), 0))
    })
}

/// Calls `f` with each vertex whose value in `column` is within `bounds` (each the column's
/// width), ascending, compared byte by byte.
pub(crate) fn visit_in(
    column: VertexColumn,
    bounds: (Bound<&[u8]>, Bound<&[u8]>),
    mut f: impl FnMut(VertexId),
) -> Result<(), TopologyError> {
    with_graph(|graph| {
        let width = usize::from(
            LowLevel::new(graph)
                .column_width(column.column())
                .ok_or(TopologyError::UndeclaredColumn(column.get()))?,
        );
        let lowest = vec![0; width];
        let highest = vec![u8::MAX; width];
        let (low, high) = bounds;
        let low_bytes = match low {
            Bound::Included(bytes) | Bound::Excluded(bytes) => bytes,
            Bound::Unbounded => lowest.as_slice(),
        };
        let high_bytes = match high {
            Bound::Included(bytes) | Bound::Excluded(bytes) => bytes,
            Bound::Unbounded => highest.as_slice(),
        };
        LowLevel::new(graph)
            .visit_node_values_in(
                column.column(),
                None,
                (low_bytes, high_bytes),
                |v, bytes| {
                    let past_low = !matches!(low, Bound::Excluded(edge) if bytes == edge);
                    let before_high = !matches!(high, Bound::Excluded(edge) if bytes == edge);
                    if past_low && before_high {
                        f(vertex_of(v));
                    }
                    ControlFlow::<()>::Continue(())
                },
            )
            .map(|_| ())
            .map_err(|error| column_error(graph, error, column, VertexId::from(0), width))
    })
}
