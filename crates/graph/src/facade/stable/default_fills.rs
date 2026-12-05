//! Default fills on this shard (ADR 0149): one record per property being filled, and the
//! vertices whose value for it a write set or removed while the fill ran.

use gleaph_graph_kernel::entry::{PropertyId, VertexId, VertexLabelId};
use gleaph_graph_kernel::federation::DefaultFillId;
use ic_stable_structures::{Memory, StableBTreeMap, Storable, storable::Bound};
use std::borrow::Cow;

const KEY_LEN: usize = 9;
const FILL_HEADER_LEN: usize = 19;

/// Which kind of row a key names.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum RowKind {
    Fill = 0,
    Touched = 1,
}

/// A row of the store: the fill of a property, or one vertex a write touched during it. Rows of
/// one property sort together, its fill first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct DefaultFillKey {
    property: u32,
    kind: RowKind,
    vertex: u32,
}

impl DefaultFillKey {
    fn fill(property: PropertyId) -> Self {
        Self {
            property: property.raw(),
            kind: RowKind::Fill,
            vertex: 0,
        }
    }

    fn touched(property: PropertyId, vertex: VertexId) -> Self {
        Self {
            property: property.raw(),
            kind: RowKind::Touched,
            vertex: u32::from(vertex),
        }
    }
}

impl Storable for DefaultFillKey {
    const BOUND: Bound = Bound::Bounded {
        max_size: KEY_LEN as u32,
        is_fixed_size: true,
    };

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        let mut bytes = Vec::with_capacity(KEY_LEN);
        bytes.extend_from_slice(&self.property.to_be_bytes());
        bytes.push(self.kind as u8);
        bytes.extend_from_slice(&self.vertex.to_be_bytes());
        Cow::Owned(bytes)
    }

    fn into_bytes(self) -> Vec<u8> {
        self.to_bytes().into_owned()
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        let bytes: [u8; KEY_LEN] = bytes
            .as_ref()
            .try_into()
            .expect("decode 9-byte DefaultFillKey");
        let [p0, p1, p2, p3, kind, v0, v1, v2, v3] = bytes;
        Self {
            property: u32::from_be_bytes([p0, p1, p2, p3]),
            kind: match kind {
                0 => RowKind::Fill,
                1 => RowKind::Touched,
                _ => panic!("decode DefaultFillKey kind {kind}"),
            },
            vertex: u32::from_be_bytes([v0, v1, v2, v3]),
        }
    }
}

/// Where a fill stands on this shard.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FillStage {
    /// Vertices below the watermark remain to be looked at.
    Filling = 0,
    /// Every vertex was looked at; the touched rows are being dropped.
    Clearing = 1,
    /// Nothing is left to do, and writes are no longer recorded.
    Finished = 2,
    /// The Router stopped the fill; its touched rows are being dropped or are gone.
    Aborted = 3,
}

impl FillStage {
    fn from_tag(tag: u8) -> Self {
        match tag {
            0 => Self::Filling,
            1 => Self::Clearing,
            2 => Self::Finished,
            3 => Self::Aborted,
            _ => panic!("decode FillStage {tag}"),
        }
    }

    /// Whether writes to the property must still be recorded.
    pub(crate) fn records_writes(self) -> bool {
        matches!(self, Self::Filling)
    }
}

/// The fill of one property on this shard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DefaultFill {
    pub(crate) id: DefaultFillId,
    pub(crate) label: VertexLabelId,
    /// Vertices at or above it were created after the fill began, with the default already.
    pub(crate) watermark: u32,
    /// The first vertex id not looked at yet.
    pub(crate) next: u32,
    pub(crate) stage: FillStage,
    /// The default, as `leaph_gql::Value` binary bytes.
    pub(crate) value: Vec<u8>,
}

impl DefaultFill {
    fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(FILL_HEADER_LEN + self.value.len());
        bytes.extend_from_slice(&self.id.raw().to_be_bytes());
        bytes.extend_from_slice(&self.label.raw().to_be_bytes());
        bytes.extend_from_slice(&self.watermark.to_be_bytes());
        bytes.extend_from_slice(&self.next.to_be_bytes());
        bytes.push(self.stage as u8);
        bytes.extend_from_slice(&self.value);
        bytes
    }

    fn decode(bytes: &[u8]) -> Self {
        let (header, value) = bytes
            .split_at_checked(FILL_HEADER_LEN)
            .expect("decode DefaultFill header");
        let word = |at: usize| -> [u8; 4] {
            header
                .get(at..at + 4)
                .and_then(|slice| slice.try_into().ok())
                .expect("decode DefaultFill word")
        };
        let id: [u8; 8] = header
            .get(..8)
            .and_then(|slice| slice.try_into().ok())
            .expect("decode DefaultFill id");
        let label: [u8; 2] = header
            .get(8..10)
            .and_then(|slice| slice.try_into().ok())
            .expect("decode DefaultFill label");
        Self {
            id: DefaultFillId::from_raw(u64::from_be_bytes(id)),
            label: VertexLabelId::from_raw(u16::from_be_bytes(label)),
            watermark: u32::from_be_bytes(word(10)),
            next: u32::from_be_bytes(word(14)),
            stage: FillStage::from_tag(header.get(18).copied().expect("decode FillStage")),
            value: value.to_vec(),
        }
    }
}

pub(crate) struct DefaultFills<M: Memory> {
    map: StableBTreeMap<DefaultFillKey, Vec<u8>, M>,
}

impl<M: Memory> DefaultFills<M> {
    pub(crate) fn init(memory: M) -> Self {
        Self {
            map: StableBTreeMap::init(memory),
        }
    }

    pub(crate) fn fill(&self, property: PropertyId) -> Option<DefaultFill> {
        self.map
            .get(&DefaultFillKey::fill(property))
            .map(|bytes| DefaultFill::decode(&bytes))
    }

    pub(crate) fn put_fill(&mut self, property: PropertyId, fill: &DefaultFill) {
        self.map
            .insert(DefaultFillKey::fill(property), fill.encode());
    }

    /// The properties whose fill still records writes.
    pub(crate) fn recording(&self) -> Vec<PropertyId> {
        self.map
            .iter()
            .filter(|entry| entry.key().kind == RowKind::Fill)
            .filter(|entry| DefaultFill::decode(&entry.value()).stage.records_writes())
            .map(|entry| PropertyId::from_raw(entry.key().property))
            .collect()
    }

    pub(crate) fn touch(&mut self, property: PropertyId, vertex: VertexId) {
        self.map
            .insert(DefaultFillKey::touched(property, vertex), Vec::new());
    }

    pub(crate) fn is_touched(&self, property: PropertyId, vertex: VertexId) -> bool {
        self.map
            .contains_key(&DefaultFillKey::touched(property, vertex))
    }

    /// Drops at most `budget` touched rows of `property`, and returns how many it dropped.
    pub(crate) fn clear_touched(&mut self, property: PropertyId, budget: u32) -> u32 {
        let start = DefaultFillKey::touched(property, VertexId::from(0u32));
        let keys: Vec<DefaultFillKey> = self
            .map
            .range(start..)
            .map(|entry| *entry.key())
            .take_while(|key| key.property == property.raw() && key.kind == RowKind::Touched)
            .take(usize::try_from(budget).unwrap_or(usize::MAX))
            .collect();
        for key in &keys {
            self.map.remove(key);
        }
        u32::try_from(keys.len()).unwrap_or(u32::MAX)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ic_stable_structures::VectorMemory;

    #[test]
    fn a_fill_and_its_touched_rows_round_trip_and_clear() {
        let mut fills = DefaultFills::init(VectorMemory::default());
        let property = PropertyId::from_raw(7);
        let fill = DefaultFill {
            id: DefaultFillId::from_raw(3),
            label: VertexLabelId::from_raw(5),
            watermark: 100,
            next: 0,
            stage: FillStage::Filling,
            value: vec![1, 2, 3],
        };
        fills.put_fill(property, &fill);
        assert_eq!(fills.fill(property), Some(fill.clone()));
        assert_eq!(fills.recording(), vec![property]);
        for vertex in [4u32, 9, 2] {
            fills.touch(property, VertexId::from(vertex));
        }
        fills.touch(PropertyId::from_raw(8), VertexId::from(4u32));
        assert!(fills.is_touched(property, VertexId::from(9u32)));
        assert!(!fills.is_touched(property, VertexId::from(5u32)));
        assert_eq!(fills.clear_touched(property, 2), 2);
        assert_eq!(fills.clear_touched(property, 2), 1);
        assert_eq!(fills.clear_touched(property, 2), 0);
        assert!(fills.is_touched(PropertyId::from_raw(8), VertexId::from(4u32)));
        assert_eq!(fills.fill(property), Some(fill.clone()));
        fills.put_fill(
            property,
            &DefaultFill {
                stage: FillStage::Finished,
                ..fill
            },
        );
        assert!(fills.recording().is_empty());
    }
}
