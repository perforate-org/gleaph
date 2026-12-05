//! Which vertex properties this shard keeps in vertex columns, and how a column holds a value.
//!
//! A property declared `INLINE` by a node type gets one column for the whole graph: every vertex
//! whose value for it has the declared scalar type keeps that value in the column, whatever its
//! labels; any other value stays in the property rows. A vertex has one value per property, so
//! the two never both hold one.
//!
//! A column holds a scalar in an order-preserving big-endian form: unsigned integers as they are,
//! signed ones with the sign bit flipped, floats as their total order. lara-graph stores each
//! block of values as differences from the block's smallest, read as big-endian unsigned
//! integers, so close values take a byte or two. Wider scalars are kept as they are.
//!
//! A property's values written before its column was declared are still in the rows: a sweep
//! moves them, a block of vertices at a time, and the record says how far it got. A value of
//! another type stays in the rows for good; the vertex is then a stray of the column, noted
//! here, so that a scan of the column can find every vertex with a value once the sweep is done.
//! The strays are a superset: a vertex may stay noted after its value left the rows.

use crate::edge_inline_property_scalar_codec::{
    decode_edge_inline_property_scalar, encode_edge_inline_property_scalar,
};
use gleaph_graph_kernel::entry::{
    EdgeInlinePropertyEncoding, EdgeInlinePropertyProfile, PropertyId, VertexId,
};
use ic_stable_structures::{Memory, StableBTreeMap, Storable, storable::Bound};
use leaph_gql::Value;
use std::borrow::Cow;
use std::collections::BTreeMap;

use crate::facade::topology::columns::VertexColumn;

/// A property's column, the scalar its values have there, and how far the sweep of the values
/// written before it got.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ColumnRecord {
    column: VertexColumn,
    sweep: Sweep,
    profile: EdgeInlinePropertyProfile,
}

/// How far the sweep of a column's values out of the rows got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Sweep {
    /// The vertices from this one on may still have a value of the column's type in the rows.
    From(VertexId),
    /// Every value of the column's type is in the column; every other value's vertex is a stray.
    Done,
}

const SWEEP_DONE: u8 = 0;
const SWEEP_FROM: u8 = 1;
/// Bytes of a stored record before the profile: the column, the sweep's tag and its vertex.
const RECORD_HEAD_LEN: usize = 7;

impl ColumnRecord {
    pub(crate) const fn column(&self) -> VertexColumn {
        self.column
    }

    pub(crate) const fn sweep(&self) -> Sweep {
        self.sweep
    }

    /// Bytes of a value in the column.
    pub(crate) const fn width(&self) -> u16 {
        self.profile.byte_width
    }

    /// `value` as the column holds it, or `None` when it is not of the column's scalar type: the
    /// scalar codec converts between numeric kinds, so only a value that reads back as itself is
    /// taken, and the rows keep the rest as they were written.
    pub(crate) fn encode(&self, value: &Value) -> Option<Vec<u8>> {
        let mut bytes = encode_edge_inline_property_scalar(&self.profile, value).ok()?;
        if decode_edge_inline_property_scalar(&self.profile, &bytes).ok()? != *value {
            return None;
        }
        order_preserving(&self.profile.encoding, &mut bytes, Way::In);
        Some(bytes)
    }

    /// The integer `n` as the column holds it, for a column of integers: `Err` with the side
    /// of the column's range it falls on when the column's type cannot hold it, and `None` for a
    /// column of anything else. Comparing these bytes compares the integers.
    pub(crate) fn integer(&self, n: i128) -> Option<Result<Vec<u8>, Outside>> {
        use EdgeInlinePropertyEncoding::{
            RawI8, RawI16, RawI32, RawI64, RawI128, RawU8, RawU16, RawU32, RawU64, RawU128,
        };
        let fits = |value: Option<Value>| {
            value.ok_or(if n < 0 {
                Outside::Below
            } else {
                Outside::Above
            })
        };
        let value = match self.profile.encoding {
            RawI8 => fits(i8::try_from(n).ok().map(Value::Int8)),
            RawI16 => fits(i16::try_from(n).ok().map(Value::Int16)),
            RawI32 => fits(i32::try_from(n).ok().map(Value::Int32)),
            RawI64 => fits(i64::try_from(n).ok().map(Value::Int64)),
            RawI128 => Ok(Value::Int128(n)),
            RawU8 => fits(u8::try_from(n).ok().map(Value::Uint8)),
            RawU16 => fits(u16::try_from(n).ok().map(Value::Uint16)),
            RawU32 => fits(u32::try_from(n).ok().map(Value::Uint32)),
            RawU64 => fits(u64::try_from(n).ok().map(Value::Uint64)),
            RawU128 => fits(u128::try_from(n).ok().map(Value::Uint128)),
            _ => return None,
        };
        match value {
            Ok(value) => self.encode(&value).map(Ok),
            Err(side) => Some(Err(side)),
        }
    }

    /// The value the column's `bytes` hold.
    pub(crate) fn decode(&self, bytes: &[u8]) -> Value {
        let mut bytes = bytes.to_vec();
        order_preserving(&self.profile.encoding, &mut bytes, Way::Out);
        decode_edge_inline_property_scalar(&self.profile, &bytes)
            .unwrap_or_else(|error| panic!("a vertex column holds an undecodable value: {error}"))
    }
}

/// Which side of a column's range an integer it cannot hold falls on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outside {
    Below,
    Above,
}

/// Which way [`order_preserving`] converts.
#[derive(Clone, Copy)]
enum Way {
    /// From the scalar codec's little-endian bytes to the column's.
    In,
    /// Back.
    Out,
}

/// Converts between the scalar codec's little-endian bytes and the column's order-preserving
/// big-endian ones, in place.
fn order_preserving(encoding: &EdgeInlinePropertyEncoding, bytes: &mut [u8], way: Way) {
    use EdgeInlinePropertyEncoding::{
        F16, F32, F64, RawBytes, RawFixed32, RawFixed64, RawI8, RawI16, RawI32, RawI64, RawI128,
        RawU8, RawU16, RawU32, RawU64, RawU128, VectorF32,
    };
    let flip_sign = |bytes: &mut [u8]| {
        if let Some(top) = bytes.first_mut() {
            *top ^= 0x80;
        }
    };
    match encoding {
        RawU8 | RawU16 | RawU32 | RawU64 | RawU128 => bytes.reverse(),
        RawI8 | RawI16 | RawI32 | RawI64 | RawI128 => match way {
            Way::In => {
                bytes.reverse();
                flip_sign(bytes);
            }
            Way::Out => {
                flip_sign(bytes);
                bytes.reverse();
            }
        },
        F16 | F32 | F64 => {
            // A float's total order: negatives with every bit flipped, the rest with the sign.
            if let Way::In = way {
                bytes.reverse();
            }
            let negative = match way {
                Way::In => bytes.first().is_some_and(|top| top & 0x80 != 0),
                Way::Out => bytes.first().is_some_and(|top| top & 0x80 == 0),
            };
            if negative {
                for byte in bytes.iter_mut() {
                    *byte = !*byte;
                }
            } else {
                flip_sign(bytes);
            }
            if let Way::Out = way {
                bytes.reverse();
            }
        }
        RawFixed32 | RawFixed64 | VectorF32 { .. } | RawBytes => {}
    }
}

/// The stored record: the column (two bytes, big-endian), the sweep (a tag byte and a vertex,
/// four bytes big-endian, zero when done) and the profile's own bytes.
impl Storable for ColumnRecord {
    const BOUND: Bound = Bound::Bounded {
        max_size: RECORD_HEAD_LEN as u32 + 512,
        is_fixed_size: false,
    };

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        let mut bytes = self.column.get().to_be_bytes().to_vec();
        let (tag, vertex) = match self.sweep {
            Sweep::Done => (SWEEP_DONE, 0),
            Sweep::From(vertex) => (SWEEP_FROM, u32::from(vertex)),
        };
        bytes.push(tag);
        bytes.extend_from_slice(&vertex.to_be_bytes());
        bytes.extend_from_slice(&self.profile.to_bytes());
        Cow::Owned(bytes)
    }

    fn into_bytes(self) -> Vec<u8> {
        self.to_bytes().into_owned()
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        let (head, profile) = bytes.split_at(RECORD_HEAD_LEN);
        let [c0, c1, tag, v0, v1, v2, v3] = head else {
            unreachable!("a record head is seven bytes")
        };
        let sweep = match *tag {
            SWEEP_DONE => Sweep::Done,
            _ => Sweep::From(VertexId::from(u32::from_be_bytes([*v0, *v1, *v2, *v3]))),
        };
        Self {
            column: VertexColumn::new(u16::from_be_bytes([*c0, *c1])),
            sweep,
            profile: EdgeInlinePropertyProfile::from_bytes(Cow::Borrowed(profile)),
        }
    }
}

/// A vertex whose value of a property with a column may be in the rows for good.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct StrayKey {
    property: u32,
    vertex: u32,
}

impl Storable for StrayKey {
    const BOUND: Bound = Bound::Bounded {
        max_size: 8,
        is_fixed_size: true,
    };

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        let mut bytes = self.property.to_be_bytes().to_vec();
        bytes.extend_from_slice(&self.vertex.to_be_bytes());
        Cow::Owned(bytes)
    }

    fn into_bytes(self) -> Vec<u8> {
        self.to_bytes().into_owned()
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        let (property, vertex) = bytes.split_at(4);
        let word = |b: &[u8]| u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
        Self {
            property: word(property),
            vertex: word(vertex),
        }
    }
}

/// Why a property cannot get a column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ColumnDeclarationError {
    /// The property already has a column of another scalar.
    Conflict { property: PropertyId },
    /// Every column number is taken.
    Exhausted,
}

/// The properties with a column, in the stable map and mirrored in the heap (every vertex
/// property read asks it), and their strays.
pub(crate) struct VertexColumns<M: Memory> {
    stored: StableBTreeMap<PropertyId, ColumnRecord, M>,
    mirror: BTreeMap<PropertyId, ColumnRecord>,
    strays: StableBTreeMap<StrayKey, (), M>,
}

impl<M: Memory> VertexColumns<M> {
    pub(crate) fn init(memory: M, strays: M) -> Self {
        let stored = StableBTreeMap::init(memory);
        let mut mirror = BTreeMap::new();
        for entry in stored.iter() {
            let (property, record) = entry.into_pair();
            mirror.insert(property, record);
        }
        Self {
            stored,
            mirror,
            strays: StableBTreeMap::init(strays),
        }
    }

    /// The first column whose sweep is not done, and the vertex it goes on from.
    pub(crate) fn next_sweep(&self) -> Option<(PropertyId, ColumnRecord, VertexId)> {
        self.mirror
            .iter()
            .find_map(|(property, record)| match record.sweep {
                Sweep::From(vertex) => Some((*property, record.clone(), vertex)),
                Sweep::Done => None,
            })
    }

    /// Whether some column's sweep is not done.
    pub(crate) fn sweeping(&self) -> bool {
        self.mirror
            .values()
            .any(|record| matches!(record.sweep, Sweep::From(_)))
    }

    /// Records how far `property`'s sweep got. A property without a column is left alone.
    pub(crate) fn set_sweep(&mut self, property: PropertyId, sweep: Sweep) {
        if let Some(record) = self.mirror.get_mut(&property) {
            record.sweep = sweep;
            self.stored.insert(property, record.clone());
        }
    }

    /// Notes `vertex` as a stray of `property`'s column.
    pub(crate) fn note_stray(&mut self, property: PropertyId, vertex: VertexId) {
        self.strays.insert(stray(property, vertex), ());
    }

    /// Forgets `vertex` as a stray of `property`'s column.
    pub(crate) fn forget_stray(&mut self, property: PropertyId, vertex: VertexId) {
        self.strays.remove(&stray(property, vertex));
    }

    /// The vertices noted as strays of `property`'s column, ascending.
    pub(crate) fn strays_of(&self, property: PropertyId) -> Vec<VertexId> {
        let from = stray(property, VertexId::from(0));
        self.strays
            .range(from..)
            .map(|entry| *entry.key())
            .take_while(|key| key.property == property.raw())
            .map(|key| VertexId::from(key.vertex))
            .collect()
    }

    /// `property`'s column, if it has one.
    pub(crate) fn get(&self, property: PropertyId) -> Option<&ColumnRecord> {
        self.mirror.get(&property)
    }

    /// Whether any property has a column.
    pub(crate) fn is_empty(&self) -> bool {
        self.mirror.is_empty()
    }

    /// Every property with a column.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (PropertyId, &ColumnRecord)> {
        self.mirror
            .iter()
            .map(|(property, record)| (*property, record))
    }

    /// Gives `property` a column of `profile`'s scalar, the next free number, once `place`
    /// has made room for it, its sweep starting at `sweep`; the record, and whether it is new.
    /// Declaring the same scalar again changes nothing and does not call `place`; when `place`
    /// fails nothing is recorded.
    pub(crate) fn declare<E: From<ColumnDeclarationError>>(
        &mut self,
        property: PropertyId,
        (profile, sweep): (EdgeInlinePropertyProfile, Sweep),
        place: impl FnOnce(&ColumnRecord) -> Result<(), E>,
    ) -> Result<(ColumnRecord, Novelty), E> {
        if let Some(record) = self.mirror.get(&property) {
            return if record.profile == profile {
                Ok((record.clone(), Novelty::Known))
            } else {
                Err(ColumnDeclarationError::Conflict { property }.into())
            };
        }
        let next = self
            .mirror
            .values()
            .map(|record| record.column.get())
            .max()
            .map_or(Some(0), |last| last.checked_add(1))
            .ok_or(ColumnDeclarationError::Exhausted)?;
        let record = ColumnRecord {
            column: VertexColumn::new(next),
            sweep,
            profile,
        };
        place(&record)?;
        self.stored.insert(property, record.clone());
        self.mirror.insert(property, record.clone());
        Ok((record, Novelty::New))
    }

    pub(crate) fn into_memories(self) -> (M, M) {
        (self.stored.into_memory(), self.strays.into_memory())
    }
}

fn stray(property: PropertyId, vertex: VertexId) -> StrayKey {
    StrayKey {
        property: property.raw(),
        vertex: u32::from(vertex),
    }
}

/// Whether a declaration made something new.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Novelty {
    New,
    Known,
}

#[cfg(test)]
mod tests {
    use super::*;
    use ic_stable_structures::VectorMemory;

    fn record(encoding: EdgeInlinePropertyEncoding, byte_width: u16) -> ColumnRecord {
        ColumnRecord {
            column: VertexColumn::new(0),
            sweep: Sweep::Done,
            profile: EdgeInlinePropertyProfile {
                byte_width,
                encoding,
            },
        }
    }

    #[test]
    fn column_bytes_sort_as_their_values() {
        let cases: Vec<(ColumnRecord, Vec<Value>)> = vec![
            (
                record(EdgeInlinePropertyEncoding::RawI64, 8),
                [i64::MIN, -300, -1, 0, 1, 7, 300, i64::MAX]
                    .into_iter()
                    .map(Value::Int64)
                    .collect(),
            ),
            (
                record(EdgeInlinePropertyEncoding::RawU32, 4),
                [0u32, 1, 255, 256, u32::MAX]
                    .into_iter()
                    .map(Value::Uint32)
                    .collect(),
            ),
            (
                record(EdgeInlinePropertyEncoding::F64, 8),
                [f64::MIN, -2.5, -1e-300, 0.0, 1e-300, 3.25, f64::MAX]
                    .into_iter()
                    .map(Value::Float64)
                    .collect(),
            ),
        ];
        for (record, values) in cases {
            let encoded: Vec<Vec<u8>> = values
                .iter()
                .map(|value| record.encode(value).expect("encodes"))
                .collect();
            assert!(encoded.windows(2).all(|w| w[0] <= w[1]), "{encoded:?}");
            for (value, bytes) in values.iter().zip(&encoded) {
                assert_eq!(&record.decode(bytes), value);
            }
        }
        assert_eq!(
            record(EdgeInlinePropertyEncoding::RawI64, 8).encode(&Value::Text("x".into())),
            None
        );
        assert_eq!(
            record(EdgeInlinePropertyEncoding::RawU32, 4).encode(&Value::Int64(5)),
            None,
            "a value of another numeric kind stays in the rows"
        );
    }

    #[test]
    fn columns_are_numbered_and_kept() {
        let memory = VectorMemory::default();
        let strays = VectorMemory::default();
        let mut columns = VertexColumns::init(memory.clone(), strays.clone());
        let int = record(EdgeInlinePropertyEncoding::RawI64, 8).profile;
        let float = record(EdgeInlinePropertyEncoding::F64, 8).profile;
        let room = |_: &ColumnRecord| Ok::<_, ColumnDeclarationError>(());
        let (a, novelty) = columns
            .declare(PropertyId::from_raw(9), (int.clone(), Sweep::Done), room)
            .unwrap();
        assert_eq!((a.column(), novelty), (VertexColumn::new(0), Novelty::New));
        let (b, _) = columns
            .declare(PropertyId::from_raw(3), (float.clone(), Sweep::Done), room)
            .unwrap();
        assert_eq!(b.column(), VertexColumn::new(1));
        assert_eq!(
            columns
                .declare(PropertyId::from_raw(9), (int.clone(), Sweep::Done), room)
                .unwrap()
                .1,
            Novelty::Known
        );
        assert_eq!(
            columns.declare(PropertyId::from_raw(9), (float.clone(), Sweep::Done), room),
            Err(ColumnDeclarationError::Conflict {
                property: PropertyId::from_raw(9)
            })
        );
        // A column without room is not recorded.
        let refused = columns.declare(
            PropertyId::from_raw(4),
            (float.clone(), Sweep::Done),
            |_| Err(ColumnDeclarationError::Exhausted),
        );
        assert_eq!(refused, Err(ColumnDeclarationError::Exhausted));
        assert_eq!(columns.get(PropertyId::from_raw(4)), None);
        let reopened = VertexColumns::init(memory, strays);
        assert_eq!(reopened.get(PropertyId::from_raw(9)), Some(&a));
        assert_eq!(reopened.get(PropertyId::from_raw(3)), Some(&b));
    }

    #[test]
    fn sweeps_and_strays_are_kept() {
        let memory = VectorMemory::default();
        let strays = VectorMemory::default();
        let mut columns = VertexColumns::init(memory.clone(), strays.clone());
        let int = record(EdgeInlinePropertyEncoding::RawI64, 8).profile;
        let room = |_: &ColumnRecord| Ok::<_, ColumnDeclarationError>(());
        let (p, q) = (PropertyId::from_raw(5), PropertyId::from_raw(6));
        let from = Sweep::From(VertexId::from(0));
        columns
            .declare(p, (int.clone(), Sweep::Done), room)
            .unwrap();
        columns.declare(q, (int, from), room).unwrap();
        assert_eq!(
            columns
                .next_sweep()
                .map(|(property, _, vertex)| (property, vertex)),
            Some((q, VertexId::from(0)))
        );
        columns.set_sweep(q, Sweep::From(VertexId::from(70_000)));
        for vertex in [3u32, 1, 9] {
            columns.note_stray(q, VertexId::from(vertex));
        }
        columns.note_stray(p, VertexId::from(2));
        columns.forget_stray(q, VertexId::from(9));
        let reopened = VertexColumns::init(memory, strays);
        assert_eq!(
            reopened.get(q).map(ColumnRecord::sweep),
            Some(Sweep::From(VertexId::from(70_000)))
        );
        assert_eq!(
            reopened.strays_of(q),
            vec![VertexId::from(1), VertexId::from(3)]
        );
        assert_eq!(reopened.strays_of(p), vec![VertexId::from(2)]);
        let mut reopened = reopened;
        reopened.set_sweep(q, Sweep::Done);
        assert_eq!(reopened.next_sweep(), None);
    }
}
