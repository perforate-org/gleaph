//! Narrowing a vertex scan by a comparison on a property with an integer vertex column.
//!
//! Once a column's sweep is done, every vertex with a value of the property is in the column or
//! among its strays (see `vertex_values`). A comparison of the property with an integer then
//! keeps no vertex outside the column's values in the compared range and the strays, so a scan
//! need only look at those: lara-graph skips the blocks of 512 ids whose smallest and largest
//! value leave them out. The candidates are a superset; the scan's filter still decides.

use core::ops::Bound;

use gleaph_graph_kernel::entry::{PropertyId, VertexId};

use super::super::stable::VERTEX_COLUMNS;
use super::super::stable::vertex_columns::{ColumnRecord, Outside, Sweep};
use super::super::topology::columns;
use super::GraphStore;
use super::error::GraphStoreError;
use super::vertex_values::column_of;

/// How a property's value compares with an integer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Comparison {
    Equal,
    Below,
    AtMost,
    Above,
    AtLeast,
}

/// The range of a property's column values a scan keeps, as the column holds them.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ColumnRange {
    property: PropertyId,
    record: ColumnRecord,
    /// `None` when no value can be kept.
    bounds: Option<(Bound<Vec<u8>>, Bound<Vec<u8>>)>,
}

impl ColumnRange {
    /// The property this range is of.
    pub(crate) const fn property(&self) -> PropertyId {
        self.property
    }

    /// Narrows the range to the values that compare with `n` as `comparison` says. `false`, and
    /// no change, when the column is not of integers.
    pub(crate) fn narrow(&mut self, comparison: Comparison, n: i128) -> bool {
        let Some(bytes) = self.record.integer(n) else {
            return false;
        };
        let (low, high) = match (comparison, bytes) {
            (Comparison::Equal, Ok(at)) => (Bound::Included(at.clone()), Bound::Included(at)),
            (Comparison::Equal, Err(_))
            | (Comparison::Below | Comparison::AtMost, Err(Outside::Below))
            | (Comparison::Above | Comparison::AtLeast, Err(Outside::Above)) => {
                self.bounds = None;
                return true;
            }
            (Comparison::Below | Comparison::AtMost, Err(Outside::Above))
            | (Comparison::Above | Comparison::AtLeast, Err(Outside::Below)) => {
                (Bound::Unbounded, Bound::Unbounded)
            }
            (Comparison::Below, Ok(at)) => (Bound::Unbounded, Bound::Excluded(at)),
            (Comparison::AtMost, Ok(at)) => (Bound::Unbounded, Bound::Included(at)),
            (Comparison::Above, Ok(at)) => (Bound::Excluded(at), Bound::Unbounded),
            (Comparison::AtLeast, Ok(at)) => (Bound::Included(at), Bound::Unbounded),
        };
        self.bounds = self.bounds.take().map(|(old_low, old_high)| {
            (
                tighter(old_low, low, Side::Low),
                tighter(old_high, high, Side::High),
            )
        });
        true
    }
}

/// Which end of a range a bound is.
#[derive(Clone, Copy)]
enum Side {
    Low,
    High,
}

/// The tighter of two bounds of one end.
fn tighter(a: Bound<Vec<u8>>, b: Bound<Vec<u8>>, side: Side) -> Bound<Vec<u8>> {
    let key = |bound: &Bound<Vec<u8>>| match bound {
        Bound::Unbounded => None,
        Bound::Included(bytes) | Bound::Excluded(bytes) => Some(bytes.clone()),
    };
    match (key(&a), key(&b)) {
        (None, _) => b,
        (_, None) => a,
        (Some(x), Some(y)) => {
            match (x.cmp(&y), side) {
                (core::cmp::Ordering::Less, Side::Low)
                | (core::cmp::Ordering::Greater, Side::High) => b,
                (core::cmp::Ordering::Greater, Side::Low)
                | (core::cmp::Ordering::Less, Side::High) => a,
                (core::cmp::Ordering::Equal, _) => {
                    if matches!(a, Bound::Excluded(_)) {
                        a
                    } else {
                        b
                    }
                }
            }
        }
    }
}

impl GraphStore {
    /// The whole range of `property`'s vertex column, to narrow: `None` when the property has no
    /// column, or its sweep is not done, so the column does not hold every value of its type.
    pub(crate) fn vertex_column_range(&self, property: PropertyId) -> Option<ColumnRange> {
        let record = column_of(property)?;
        (record.sweep() == Sweep::Done).then_some(ColumnRange {
            property,
            record,
            bounds: Some((Bound::Unbounded, Bound::Unbounded)),
        })
    }

    /// The vertices that may hold a value of `range`'s property in the range, ascending: those
    /// whose column value is in it, and the column's strays. Deleted vertices may be among them.
    ///
    /// # Errors
    ///
    /// A topology error when the column cannot be read.
    pub(crate) fn vertex_column_candidates(
        &self,
        range: &ColumnRange,
    ) -> Result<Vec<VertexId>, GraphStoreError> {
        let mut out = VERTEX_COLUMNS.with_borrow(|catalog| catalog.strays_of(range.property));
        if let Some((low, high)) = &range.bounds {
            let bounds = (as_slice(low), as_slice(high));
            columns::visit_in(range.record.column(), bounds, |vertex| out.push(vertex))?;
            out.sort_unstable();
            out.dedup();
        }
        Ok(out)
    }
}

fn as_slice(bound: &Bound<Vec<u8>>) -> Bound<&[u8]> {
    match bound {
        Bound::Unbounded => Bound::Unbounded,
        Bound::Included(bytes) => Bound::Included(bytes),
        Bound::Excluded(bytes) => Bound::Excluded(bytes),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gleaph_graph_kernel::entry::{EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile};
    use leaph_gql::Value;

    /// A store with `count` vertices and property `n` in an INT8 column holding each vertex's
    /// index less 64, swept.
    fn int8_column(count: i8) -> (GraphStore, PropertyId) {
        let store = GraphStore::new();
        let n = store.get_or_insert_property_id("n").expect("property");
        let profile = EdgeInlinePropertyProfile {
            byte_width: 1,
            encoding: EdgeInlinePropertyEncoding::RawI8,
        };
        store.declare_vertex_column(n, profile).expect("column");
        for i in 0..count {
            let vertex = store.insert_vertex().expect("vertex");
            store
                .set_vertex_property(vertex, n, Value::Int8(i - 64))
                .expect("value");
        }
        (store, n)
    }

    fn values(store: &GraphStore, range: &ColumnRange) -> Vec<i32> {
        store
            .vertex_column_candidates(range)
            .expect("candidates")
            .into_iter()
            .map(|vertex| i32::try_from(u32::from(vertex)).expect("small") - 64)
            .collect()
    }

    #[test]
    fn integers_outside_the_column_type_bound_the_range_by_their_side() {
        let (store, n) = int8_column(127);
        let range = |steps: &[(Comparison, i128)]| {
            let mut range = store.vertex_column_range(n).expect("range");
            for (comparison, value) in steps {
                assert!(range.narrow(*comparison, *value));
            }
            values(&store, &range)
        };
        let all: Vec<i32> = (-64..63).collect();
        assert_eq!(range(&[(Comparison::Above, 300)]), Vec::<i32>::new());
        assert_eq!(range(&[(Comparison::Below, 300)]), all);
        assert_eq!(range(&[(Comparison::AtLeast, -300)]), all);
        assert_eq!(range(&[(Comparison::AtMost, -300)]), Vec::<i32>::new());
        assert_eq!(range(&[(Comparison::Equal, 1000)]), Vec::<i32>::new());
        assert_eq!(range(&[(Comparison::Equal, -3)]), vec![-3]);
        // The tighter bound of each end wins; at a tie, the excluded one.
        assert_eq!(
            range(&[
                (Comparison::AtLeast, -10),
                (Comparison::Above, -5),
                (Comparison::AtLeast, -7),
                (Comparison::AtMost, 2),
                (Comparison::Below, 2),
                (Comparison::AtMost, 5),
            ]),
            vec![-4, -3, -2, -1, 0, 1]
        );
        assert_eq!(
            range(&[(Comparison::Above, 3), (Comparison::Below, 3)]),
            Vec::<i32>::new()
        );
    }

    #[test]
    fn a_column_still_sweeping_or_of_floats_does_not_narrow() {
        let store = GraphStore::new();
        let x = store.get_or_insert_property_id("x").expect("property");
        let vertex = store.insert_vertex().expect("vertex");
        store
            .set_vertex_property(vertex, x, Value::Float64(1.0))
            .expect("value");
        let profile = EdgeInlinePropertyProfile {
            byte_width: 8,
            encoding: EdgeInlinePropertyEncoding::F64,
        };
        store.declare_vertex_column(x, profile).expect("column");
        assert_eq!(store.vertex_column_range(x), None, "sweep pending");
        store.run_timer_maintenance_tick().expect("sweep");
        let mut range = store.vertex_column_range(x).expect("swept");
        assert!(!range.narrow(Comparison::Equal, 1));
        assert_eq!(store.vertex_column_range(PropertyId::from_raw(999)), None);
    }
}
