//! A vertex's property values in both of their homes: the property rows, and the vertex columns
//! of the properties a node type declares `INLINE`.
//!
//! A property with a column keeps a vertex's value there when the value has the column's scalar
//! type, and in the rows otherwise; a write moves the value to its home and takes it out of the
//! other, so a vertex has a value in at most one of them. Every read and write of a vertex
//! property goes through here.
//!
//! A value in the rows of a property with a column marks its vertex a stray of the column, and
//! the values written before the column was declared are swept into it by the maintenance pass,
//! so that once the sweep is done the column and its strays hold every vertex with a value.

use core::ops::ControlFlow;

use gleaph_graph_kernel::entry::{EdgeInlinePropertyProfile, PropertyId, VertexId};
use leaph_gql::Value;

use super::super::stable::vertex_columns::{ColumnRecord, Novelty, Sweep, VertexColumns};
use super::super::stable::vertex_properties::VertexPropertyKey;
use super::super::stable::{VERTEX_COLUMNS, VERTEX_PROPERTIES};
use super::super::topology::columns;
use super::GraphStore;
use super::error::GraphStoreError;

/// Vertices one sweep step looks at: a block of the node columns.
pub(crate) const SWEEP_VERTICES: u32 = 512;

/// What a sweep step did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Swept {
    /// Every column's sweep was done; nothing was looked at.
    Nothing,
    /// One step was taken.
    Step,
}

/// Where a written value goes.
pub(super) enum Home {
    /// The property's column, as these bytes.
    Column(ColumnRecord, Vec<u8>),
    /// The rows; the property may have a column the value does not fit.
    Rows(Option<ColumnRecord>),
}

impl Home {
    /// Where `value` of `property` goes.
    pub(super) fn of(property: PropertyId, value: &Value) -> Self {
        match column_of(property) {
            Some(record) => match record.encode(value) {
                Some(bytes) => Self::Column(record, bytes),
                None => Self::Rows(Some(record)),
            },
            None => Self::Rows(None),
        }
    }
}

/// `property`'s column, if it has one.
pub(super) fn column_of(property: PropertyId) -> Option<ColumnRecord> {
    VERTEX_COLUMNS.with_borrow(|columns| {
        if columns.is_empty() {
            None
        } else {
            columns.get(property).cloned()
        }
    })
}

/// Every property with a column, in property-id order.
fn all_columns() -> Vec<(PropertyId, ColumnRecord)> {
    VERTEX_COLUMNS.with_borrow(|columns| {
        columns
            .iter()
            .map(|(property, record)| (property, record.clone()))
            .collect()
    })
}

/// `vertex`'s value in `record`'s column. An unknown vertex has none.
fn read_column(vertex: VertexId, record: &ColumnRecord) -> Option<Value> {
    let mut bytes = vec![0; usize::from(record.width())];
    matches!(columns::read(vertex, record.column(), &mut bytes), Ok(true))
        .then(|| record.decode(&bytes))
}

/// `vertex`'s value for `property`, wherever it is.
pub(super) fn get(vertex: VertexId, property: PropertyId) -> Option<Value> {
    column_of(property)
        .and_then(|record| read_column(vertex, &record))
        .or_else(|| VERTEX_PROPERTIES.with_borrow(|rows| rows.get(vertex, property)))
}

/// Adds `vertex`'s column values to `values`, which is in property-id order and stays so.
fn add_column_values(vertex: VertexId, values: &mut Vec<(PropertyId, Value)>) {
    for (property, record) in all_columns() {
        if let Some(value) = read_column(vertex, &record) {
            insert_in_order(values, property, value);
        }
    }
}

/// Every value of `vertex`, in property-id order.
pub(super) fn properties_for(vertex: VertexId) -> Vec<(PropertyId, Value)> {
    let mut values = VERTEX_PROPERTIES.with_borrow(|rows| rows.properties_for(vertex));
    add_column_values(vertex, &mut values);
    values
}

/// Calls `f` with every value of `vertex`, in property-id order.
pub(super) fn for_each(vertex: VertexId, mut f: impl FnMut(PropertyId, Value)) {
    if any_columns() {
        for (property, value) in properties_for(vertex) {
            f(property, value);
        }
    } else {
        VERTEX_PROPERTIES.with_borrow(|rows| rows.for_each_property_for(vertex, f));
    }
}

/// Whether some property has a column.
fn any_columns() -> bool {
    VERTEX_COLUMNS.with_borrow(|columns| !columns.is_empty())
}

/// Puts `bytes` in `vertex`'s place in `record`'s column and takes `property` out of the rows;
/// the value it replaces.
fn put_in_column(
    vertex: VertexId,
    property: PropertyId,
    record: &ColumnRecord,
    bytes: &[u8],
) -> Result<Option<Value>, GraphStoreError> {
    let mut previous = vec![0; usize::from(record.width())];
    let had = columns::read(vertex, record.column(), &mut previous)?;
    columns::write(vertex, record.column(), bytes)?;
    let from_rows = VERTEX_PROPERTIES.with_borrow_mut(|rows| rows.remove(vertex, property));
    if from_rows.is_some() {
        VERTEX_COLUMNS.with_borrow_mut(|catalog| catalog.forget_stray(property, vertex));
    }
    Ok(if had {
        Some(record.decode(&previous))
    } else {
        from_rows
    })
}

/// Takes `vertex`'s value out of `record`'s column; the value it had.
fn take_from_column(
    vertex: VertexId,
    record: &ColumnRecord,
) -> Result<Option<Value>, GraphStoreError> {
    let mut previous = vec![0; usize::from(record.width())];
    if !columns::read(vertex, record.column(), &mut previous)? {
        return Ok(None);
    }
    columns::clear(vertex, record.column())?;
    Ok(Some(record.decode(&previous)))
}

/// Writes `value` of `property` to the column `home` names (a value for the rows is the caller's
/// to write), or takes the property out of its column when the value goes to the rows; the
/// value the column had.
pub(super) fn settle(
    vertex: VertexId,
    property: PropertyId,
    home: &Home,
) -> Result<Option<Value>, GraphStoreError> {
    match home {
        Home::Column(record, bytes) => put_in_column(vertex, property, record, bytes),
        Home::Rows(Some(record)) => {
            VERTEX_COLUMNS.with_borrow_mut(|catalog| catalog.note_stray(property, vertex));
            take_from_column(vertex, record)
        }
        Home::Rows(None) => Ok(None),
    }
}

/// Takes `vertex`'s value for `property` out of both homes; the value it had.
pub(super) fn remove(
    vertex: VertexId,
    property: PropertyId,
) -> Result<Option<Value>, GraphStoreError> {
    let record = column_of(property);
    let from_column = match &record {
        Some(record) => take_from_column(vertex, record)?,
        None => None,
    };
    let from_rows = VERTEX_PROPERTIES.with_borrow_mut(|rows| rows.remove(vertex, property));
    if record.is_some() && from_rows.is_some() {
        VERTEX_COLUMNS.with_borrow_mut(|catalog| catalog.forget_stray(property, vertex));
    }
    Ok(from_column.or(from_rows))
}

/// Writes `assignments` (validated), each to its home, rows in one pass.
pub(super) fn put_all(
    assignments: &[(VertexId, PropertyId, Value)],
) -> Result<(), GraphStoreError> {
    if !any_columns() {
        VERTEX_PROPERTIES.with_borrow_mut(|rows| rows.set_all(assignments))?;
        return Ok(());
    }
    let mut to_rows = Vec::with_capacity(assignments.len());
    for (vertex, property, value) in assignments {
        let home = Home::of(*property, value);
        settle(*vertex, *property, &home)?;
        if let Home::Rows(_) = home {
            to_rows.push((*vertex, *property, value.clone()));
        }
    }
    VERTEX_PROPERTIES.with_borrow_mut(|rows| rows.set_all(&to_rows))?;
    Ok(())
}

/// Takes every value of `vertex` out of the columns; the values, in property-id order.
pub(super) fn clear_columns(vertex: VertexId) -> Result<Vec<(PropertyId, Value)>, GraphStoreError> {
    let mut cleared = Vec::new();
    for (property, record) in all_columns() {
        if let Some(value) = take_from_column(vertex, &record)? {
            cleared.push((property, value));
        }
    }
    Ok(cleared)
}

/// Adds the column values of `vertex_ids` (ascending and distinct) to `values`, one list in
/// property-id order for each vertex, in their order.
pub(super) fn add_columns_of(vertex_ids: &[VertexId], values: &mut [Vec<(PropertyId, Value)>]) {
    if !any_columns() {
        return;
    }
    for (property, record) in all_columns() {
        let read = columns::read_each(record.column(), vertex_ids, |vertex, bytes| {
            let Ok(at) = vertex_ids.binary_search(&vertex) else {
                return;
            };
            if let Some(values) = values.get_mut(at) {
                insert_in_order(values, property, record.decode(bytes));
            }
        });
        if read.is_err() {
            // An unknown vertex fails the batch before any visit; read the others one at a time.
            for (vertex, values) in vertex_ids.iter().zip(values.iter_mut()) {
                if let Some(value) = read_column(*vertex, &record) {
                    insert_in_order(values, property, value);
                }
            }
        }
    }
}

/// Inserts `(property, value)` into `values`, which is in property-id order and stays so.
fn insert_in_order(values: &mut Vec<(PropertyId, Value)>, property: PropertyId, value: Value) {
    let at = values.partition_point(|(id, _)| *id < property);
    values.insert(at, (property, value));
}

/// Merges the column values into `rows`, a batch of up to `max` rows after `after` in key order:
/// the column values whose keys fall after `after` and up to the batch's last key (to the end
/// when the rows ran out first), cut back to `max` entries.
pub(super) fn merge_scan(
    after: Option<VertexPropertyKey>,
    max: u32,
    rows: Vec<(VertexPropertyKey, Value)>,
) -> Vec<(VertexPropertyKey, Value)> {
    let records = all_columns();
    if records.is_empty() {
        return rows;
    }
    let max = usize::try_from(max).unwrap_or(usize::MAX);
    let end = (rows.len() == max)
        .then(|| rows.last().map(|(key, _)| *key))
        .flatten();
    let mut merged = rows;
    for (property, record) in records {
        // Visit from `after`'s own vertex: its key is before this property's when the property
        // is the greater.
        let from = after.and_then(|after| {
            u32::from(after.vertex_id())
                .checked_sub(1)
                .map(VertexId::from)
        });
        let mut taken = 0usize;
        let visit = |vertex: VertexId, bytes: &[u8]| {
            let key = VertexPropertyKey::new(vertex, property);
            if end.is_some_and(|end| key > end) || taken == max {
                return ControlFlow::Break(());
            }
            if after.is_none_or(|after| key > after) {
                merged.push((key, record.decode(bytes)));
                taken += 1;
            }
            ControlFlow::Continue(())
        };
        let _ = columns::visit(record.column(), from, visit);
    }
    merged.sort_by_key(|(key, _)| *key);
    merged.truncate(max);
    merged
}

/// The vertices with a value in `property`'s column, ascending.
#[cfg(test)]
pub(super) fn values_in_column(property: PropertyId) -> Vec<VertexId> {
    let Some(record) = column_of(property) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let _ = columns::visit(record.column(), None, |vertex, _| {
        out.push(vertex);
        ControlFlow::<()>::Continue(())
    });
    out
}

impl GraphStore {
    /// Keeps the values of `property_id` of `profile`'s scalar type in a vertex column from now
    /// on: a value already in the rows moves there when it is next written. Declaring the same
    /// type again changes nothing.
    ///
    /// # Errors
    ///
    /// [`GraphStoreError::VertexColumnConflict`] when the property already has a column of
    /// another type, [`GraphStoreError::VertexColumnsExhausted`], and a topology error when the
    /// column cannot be made; nothing changes then.
    pub(crate) fn declare_vertex_column(
        &self,
        property_id: PropertyId,
        profile: EdgeInlinePropertyProfile,
    ) -> Result<Novelty, GraphStoreError> {
        crate::property::ensure_property_id(property_id).map_err(|id| {
            GraphStoreError::PropertyValue(
                super::super::stable::vertex_properties::VertexPropertyStoreError::ReservedPropertyId(id),
            )
        })?;
        // Values written before the column are in the rows until the sweep moves them.
        let sweep = if self.vertex_count() == 0 {
            Sweep::Done
        } else {
            Sweep::From(VertexId::from(0))
        };
        let novelty = VERTEX_COLUMNS.with_borrow_mut(|catalog| {
            catalog
                .declare(property_id, (profile, sweep), |record| {
                    columns::declare(record.column(), record.width()).map_err(GraphStoreError::from)
                })
                .map(|(_, novelty)| novelty)
        })?;
        if novelty == Novelty::New && sweep != Sweep::Done {
            crate::facade::maintenance_timer::arm_if_needed();
        }
        Ok(novelty)
    }

    /// One step of sweeping the values written before a column was declared out of the rows:
    /// up to [`SWEEP_VERTICES`] vertices of the first column whose sweep is not done. Each value
    /// of the column's type moves to the column; any other leaves its vertex a stray. Returns
    /// whether a sweep was left to step.
    ///
    /// # Errors
    ///
    /// A topology error when a value cannot be written to its column; the step's earlier moves
    /// stand (each is whole) and the sweep resumes from where it was.
    pub(crate) fn sweep_vertex_columns_step(&self) -> Result<Swept, GraphStoreError> {
        let Some((property, record, from)) = VERTEX_COLUMNS.with_borrow(VertexColumns::next_sweep)
        else {
            return Ok(Swept::Nothing);
        };
        let count = self.vertex_count();
        let start = u32::from(from);
        let end = start.saturating_add(SWEEP_VERTICES).min(count);
        for raw in start..end {
            let vertex = VertexId::from(raw);
            if !self.is_vertex_live(vertex) {
                continue;
            }
            let Some(value) = VERTEX_PROPERTIES.with_borrow(|rows| rows.get(vertex, property))
            else {
                continue;
            };
            match record.encode(&value) {
                Some(bytes) => {
                    put_in_column(vertex, property, &record, &bytes)?;
                }
                None => {
                    VERTEX_COLUMNS.with_borrow_mut(|catalog| catalog.note_stray(property, vertex));
                }
            }
        }
        let sweep = if end >= count {
            Sweep::Done
        } else {
            Sweep::From(VertexId::from(end))
        };
        VERTEX_COLUMNS.with_borrow_mut(|catalog| catalog.set_sweep(property, sweep));
        Ok(Swept::Step)
    }

    /// Whether some column's sweep is not done.
    pub(crate) fn vertex_column_sweep_pending(&self) -> bool {
        VERTEX_COLUMNS.with_borrow(VertexColumns::sweeping)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gleaph_graph_kernel::entry::EdgeInlinePropertyEncoding;

    fn int64() -> EdgeInlinePropertyProfile {
        EdgeInlinePropertyProfile {
            byte_width: 8,
            encoding: EdgeInlinePropertyEncoding::RawI64,
        }
    }

    /// A store with properties `name` (rows only) and `age` (a column of INT64), and `count`
    /// vertices.
    fn store_with_column(count: usize) -> (GraphStore, PropertyId, PropertyId, Vec<VertexId>) {
        let store = GraphStore::new();
        let name = store.get_or_insert_property_id("name").expect("property");
        let age = store.get_or_insert_property_id("age").expect("property");
        assert_eq!(
            store.declare_vertex_column(age, int64()).expect("column"),
            Novelty::New
        );
        let vertices = (0..count)
            .map(|_| store.insert_vertex().expect("vertex"))
            .collect();
        (store, name, age, vertices)
    }

    fn sorted(mut values: Vec<(PropertyId, Value)>) -> Vec<(PropertyId, Value)> {
        values.sort_by_key(|(property, _)| *property);
        values
    }

    fn in_rows(vertex: VertexId, property: PropertyId) -> Option<Value> {
        VERTEX_PROPERTIES.with_borrow(|rows| rows.get(vertex, property))
    }

    /// A value of the column's type lives in the column only; any other value of the property
    /// lives in the rows only, and each write moves the value to its home.
    #[test]
    fn a_value_lives_in_its_home_only() {
        let (store, name, age, vertices) = store_with_column(3);
        let [a, b, c] = vertices[..] else {
            unreachable!()
        };
        store
            .set_vertex_property(a, age, Value::Int64(30))
            .expect("age");
        store
            .set_vertex_property(a, name, Value::Text("a".into()))
            .expect("name");
        store
            .set_vertex_property(b, age, Value::Text("old".into()))
            .expect("age");
        assert_eq!(store.vertex_property(a, age), Some(Value::Int64(30)));
        assert_eq!(in_rows(a, age), None);
        assert_eq!(
            store.vertex_property(b, age),
            Some(Value::Text("old".into()))
        );
        assert_eq!(values_in_column(age), vec![a]);
        assert_eq!(
            store.vertex_properties(a),
            sorted(vec![
                (name, Value::Text("a".into())),
                (age, Value::Int64(30))
            ])
        );

        // Into the column and out of the rows, and back.
        assert_eq!(
            store
                .set_vertex_property(b, age, Value::Int64(41))
                .expect("age"),
            Some(Value::Text("old".into()))
        );
        assert_eq!((in_rows(b, age), values_in_column(age)), (None, vec![a, b]));
        assert_eq!(
            store
                .set_vertex_property(b, age, Value::Float64(1.5))
                .expect("age"),
            Some(Value::Int64(41))
        );
        assert_eq!(values_in_column(age), vec![a]);
        assert_eq!(in_rows(b, age), Some(Value::Float64(1.5)));

        // Removing takes the value from wherever it is.
        assert_eq!(
            store.remove_vertex_property(a, age).expect("remove"),
            Some(Value::Int64(30))
        );
        assert_eq!(
            store.remove_vertex_property(b, age).expect("remove"),
            Some(Value::Float64(1.5))
        );
        assert_eq!(store.remove_vertex_property(c, age).expect("remove"), None);
        assert_eq!(values_in_column(age), Vec::<VertexId>::new());
        assert_eq!(store.vertex_properties(b), Vec::new());
    }

    #[test]
    fn declaring_again_or_otherwise() {
        let (store, _, age, _) = store_with_column(0);
        assert_eq!(
            store.declare_vertex_column(age, int64()).expect("same"),
            Novelty::Known
        );
        let float = EdgeInlinePropertyProfile {
            byte_width: 8,
            encoding: EdgeInlinePropertyEncoding::F64,
        };
        assert!(matches!(
            store.declare_vertex_column(age, float),
            Err(GraphStoreError::VertexColumnConflict { property_id }) if property_id == age
        ));
    }

    /// Several writes at once land where single writes would.
    #[test]
    fn bulk_writes_go_to_each_home() {
        let (store, name, age, vertices) = store_with_column(4);
        store
            .set_vertex_property(vertices[1], age, Value::Text("x".into()))
            .expect("age");
        let assignments: Vec<(VertexId, PropertyId, Value)> = vec![
            (vertices[0], age, Value::Int64(1)),
            (vertices[0], name, Value::Text("n".into())),
            (vertices[1], age, Value::Int64(2)),
            (vertices[2], age, Value::Bool(true)),
        ];
        store
            .commit_vertex_property_writes_bulk(&assignments, 0.into())
            .expect("bulk");
        store
            .set_vertex_properties_with_mutation_id(
                vertices[3],
                vec![(age, Value::Int64(4)), (name, Value::Text("m".into()))],
                0.into(),
            )
            .expect("several");
        assert_eq!(
            values_in_column(age),
            vec![vertices[0], vertices[1], vertices[3]]
        );
        assert_eq!(in_rows(vertices[1], age), None);
        assert_eq!(in_rows(vertices[2], age), Some(Value::Bool(true)));
        assert_eq!(
            store.vertex_properties(vertices[3]),
            sorted(vec![
                (name, Value::Text("m".into())),
                (age, Value::Int64(4))
            ])
        );
    }

    /// A deleted vertex leaves nothing in the column.
    #[test]
    fn deleting_a_vertex_clears_its_column_values() {
        let (store, _, age, vertices) = store_with_column(2);
        for (i, &vertex) in vertices.iter().enumerate() {
            store
                .set_vertex_property(vertex, age, Value::Int64(i as i64))
                .expect("age");
        }
        store.delete_vertex(vertices[0]).expect("delete");
        assert_eq!(values_in_column(age), vec![vertices[1]]);
    }

    /// The key-ordered scan, page by page, is every value once in key order, whichever home it
    /// is in; and a vertex's record read alone or swept with others is the same.
    #[test]
    fn scans_and_records_see_both_homes() {
        let (store, name, age, vertices) = store_with_column(1100);
        let mut expected = Vec::new();
        for (index, &vertex) in vertices.iter().enumerate() {
            if index % 3 != 0 {
                let value = Value::Text(format!("v{index}"));
                store
                    .set_vertex_property(vertex, name, value.clone())
                    .expect("name");
                expected.push((VertexPropertyKey::new(vertex, name), value));
            }
            let age_value = match index % 4 {
                0 => Some(Value::Int64(index as i64)),
                1 => Some(Value::Text("unknown".into())),
                _ => None,
            };
            if let Some(value) = age_value {
                store
                    .set_vertex_property(vertex, age, value.clone())
                    .expect("age");
                expected.push((VertexPropertyKey::new(vertex, age), value));
            }
        }
        expected.sort_by_key(|(key, _)| *key);
        for limit in [1, 7, 64, 5000] {
            let mut scanned = Vec::new();
            let mut after = None;
            loop {
                let page = store
                    .scan_vertex_properties_batch(after, limit)
                    .expect("scan");
                let Some((last, _)) = page.last() else {
                    break;
                };
                after = Some(GraphStore::vertex_property_cursor(*last));
                scanned.extend(page);
            }
            assert_eq!(scanned, expected, "limit {limit}");
        }
        let ids: Vec<VertexId> = vertices[5..30].to_vec();
        let alone: Vec<Vec<(PropertyId, Value)>> = ids
            .iter()
            .map(|&vertex| store.vertex_property_fields(vertex))
            .collect();
        assert_eq!(store.vertex_property_fields_swept(&ids), Some(alone));
    }

    /// An index on a property with a column sees each change against the value it replaces,
    /// whichever home either is in.
    #[test]
    fn index_changes_follow_the_value_across_homes() {
        use crate::facade::FederationRouting;
        use crate::index::pending::{PendingPostingOp, clear_pending, take_pending};
        use candid::Principal;
        use gleaph_graph_kernel::entry::VertexLabelId;
        use gleaph_graph_kernel::federation::ShardId;
        use gleaph_graph_kernel::index::{
            IndexMaintenancePhase, IndexedPropertyCatalog, IndexedVertexMembership, PhysicalIndexId,
        };

        let (store, _, age, vertices) = store_with_column(1);
        let vertex = vertices[0];
        store
            .set_federation_routing(Some(FederationRouting {
                router_canister: Principal::management_canister(),
                index_canister: Principal::management_canister(),
                shard_id: ShardId::new(0),
                vector_canister: None,
                text_targets: Default::default(),
            }))
            .expect("routing");
        store
            .set_vertex_labels(vertex, [VertexLabelId::from_raw(1)])
            .expect("label");
        let _catalog = crate::index::catalog_context::enter(IndexedPropertyCatalog {
            vertex_indexes: vec![IndexedVertexMembership {
                physical_index_id: PhysicalIndexId::new(1_001).expect("physical id"),
                catalog_epoch: 1,
                phase: IndexMaintenancePhase::Active,
                property_id: age.raw(),
                label_id: 1,
                field_path: String::new(),
                ancestor_property_id: 0,
            }],
            ..Default::default()
        });
        clear_pending();
        let mut postings: Vec<Vec<u8>> = Vec::new();
        let mut step = |write: &dyn Fn()| {
            write();
            for op in take_pending() {
                match op {
                    PendingPostingOp::Insert { payload_bytes, .. } => postings.push(payload_bytes),
                    PendingPostingOp::Remove { payload_bytes, .. } => {
                        let at = postings
                            .iter()
                            .position(|posted| *posted == payload_bytes)
                            .expect("a removal names a posted value");
                        postings.remove(at);
                    }
                }
            }
            postings.len()
        };
        let set = |value: Value| {
            move || {
                store
                    .set_vertex_property(vertex, age, value.clone())
                    .expect("age");
            }
        };
        assert_eq!(step(&set(Value::Int64(5))), 1);
        assert_eq!(step(&set(Value::Int64(6))), 1);
        assert_eq!(step(&set(Value::Text("six".into()))), 1);
        assert_eq!(step(&set(Value::Int64(7))), 1);
        assert_eq!(
            step(&|| {
                store.remove_vertex_property(vertex, age).expect("remove");
            }),
            0
        );
    }

    fn strays(property: PropertyId) -> Vec<VertexId> {
        VERTEX_COLUMNS.with_borrow(|catalog| catalog.strays_of(property))
    }

    fn sweep_of(property: PropertyId) -> Sweep {
        column_of(property).expect("column").sweep()
    }

    /// A value in the rows of a property with a column marks its vertex a stray, and a value
    /// leaving the rows unmarks it.
    #[test]
    fn a_value_in_the_rows_marks_its_vertex_a_stray() {
        let (store, _, age, vertices) = store_with_column(2);
        let [a, b] = vertices[..] else { unreachable!() };
        store
            .set_vertex_property(a, age, Value::Text("old".into()))
            .expect("age");
        store
            .set_vertex_property(b, age, Value::Int64(3))
            .expect("age");
        assert_eq!(strays(age), vec![a]);
        store
            .set_vertex_property(a, age, Value::Int64(4))
            .expect("age");
        assert_eq!(strays(age), Vec::<VertexId>::new());
        store
            .set_vertex_property(b, age, Value::Float64(0.5))
            .expect("age");
        assert_eq!(strays(age), vec![b]);
        store.remove_vertex_property(b, age).expect("remove");
        assert_eq!(strays(age), Vec::<VertexId>::new());
    }

    /// Values written before a column was declared stay in the rows until a timer pass sweeps
    /// them: values of the column's type into the column, the rest marking strays.
    #[test]
    fn a_timer_pass_sweeps_older_values_into_the_column() {
        let store = GraphStore::new();
        let age = store.get_or_insert_property_id("age").expect("property");
        let count = SWEEP_VERTICES as usize * 2 + 3;
        let vertices: Vec<VertexId> = (0..count)
            .map(|_| store.insert_vertex().expect("vertex"))
            .collect();
        for (i, vertex) in vertices.iter().enumerate() {
            let value = match i % 3 {
                0 => Value::Int64(i64::try_from(i).expect("small")),
                1 => Value::Text("n/a".into()),
                _ => continue,
            };
            store.set_vertex_property(*vertex, age, value).expect("age");
        }
        assert_eq!(
            store.declare_vertex_column(age, int64()).expect("column"),
            Novelty::New
        );
        assert_eq!(sweep_of(age), Sweep::From(VertexId::from(0)));
        assert!(store.maintenance_pending());
        // Reads see the values wherever they are, before and after.
        assert_eq!(
            store.vertex_property(vertices[3], age),
            Some(Value::Int64(3))
        );
        // A pass at the end of a message does not sweep.
        store.drain_maintenance_at_message_end().expect("drain");
        assert_eq!(values_in_column(age), Vec::<VertexId>::new());

        let report = store.run_timer_maintenance_tick().expect("tick");
        assert_eq!(
            report.processed_work_items, 3,
            "one step a block of vertices"
        );
        assert_eq!(report.remaining_queue_len, 0);
        assert_eq!(sweep_of(age), Sweep::Done);
        assert!(!store.maintenance_pending());
        let ints: Vec<VertexId> = vertices.iter().copied().step_by(3).collect();
        let texts: Vec<VertexId> = vertices.iter().copied().skip(1).step_by(3).collect();
        assert_eq!(values_in_column(age), ints);
        assert_eq!(strays(age), texts);
        assert_eq!(in_rows(vertices[3], age), None);
        assert_eq!(
            store.vertex_property(vertices[3], age),
            Some(Value::Int64(3))
        );
        assert_eq!(
            store.vertex_property(vertices[1], age),
            Some(Value::Text("n/a".into()))
        );
    }

    /// A column declared on a graph without vertices has nothing to sweep.
    #[test]
    fn a_column_of_an_empty_graph_is_swept_at_once() {
        let (store, _, age, _) = store_with_column(0);
        assert_eq!(sweep_of(age), Sweep::Done);
        assert!(!store.maintenance_pending());
    }
}
