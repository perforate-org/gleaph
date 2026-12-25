//! The number types a graph type gives its properties, as the Router names them to a shard
//! (ADR 0174).
//!
//! A shard keeps no schema (ADR 0013), but it is the one that knows which labels an element has
//! when it writes. So the Router sends what each label declares, and the shard looks up the type
//! of the value that it is about to keep.

use crate::entry::{EdgeLabelId, PropertyId, VertexLabelId};
use candid::CandidType;
use serde::{Deserialize, Serialize};

/// The type of a property that holds numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub enum NumberType {
    Int8,
    Int16,
    Int32,
    Int64,
    Int128,
    Int256,
    /// A signed integer of at most `precision` digits.
    IntPrecision {
        precision: u64,
    },
    Uint8,
    Uint16,
    Uint32,
    Uint64,
    Uint128,
    Uint256,
    /// An unsigned integer of at most `precision` digits.
    UintPrecision {
        precision: u64,
    },
    Float16,
    Float32,
    Float64,
    Float128,
    Float256,
    /// `FLOAT(precision, scale)`.
    FloatPrecision {
        precision: u64,
        scale: Option<u64>,
    },
    /// `DECIMAL(precision, scale)`; without a precision, any decimal.
    Decimal {
        precision: Option<u64>,
        scale: Option<u64>,
    },
}

/// The label whose type declares a property.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub enum DeclaringLabel {
    Vertex(VertexLabelId),
    Edge(EdgeLabelId),
}

/// A property that `label` declares to be a `number`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct DeclaredNumber {
    pub property: PropertyId,
    pub label: DeclaringLabel,
    pub number: NumberType,
}

impl DeclaredNumber {
    /// The type that `property` has on an element with `labels`, by the `declared` ones: `None`
    /// when none of the labels declares it a number, or when two declare it differently.
    #[must_use]
    pub fn of(
        declared: &[Self],
        property: PropertyId,
        labels: impl IntoIterator<Item = DeclaringLabel> + Clone,
    ) -> Option<NumberType> {
        let mut found = None;
        for entry in declared.iter().filter(|entry| entry.property == property) {
            if !labels.clone().into_iter().any(|label| label == entry.label) {
                continue;
            }
            if found.is_some_and(|number| number != entry.number) {
                return None;
            }
            found = Some(entry.number);
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn price(label: u16, number: NumberType) -> DeclaredNumber {
        DeclaredNumber {
            property: PropertyId::from_raw(1),
            label: DeclaringLabel::Vertex(VertexLabelId::from_raw(label)),
            number,
        }
    }

    fn of(declared: &[DeclaredNumber], property: u32, labels: &[u16]) -> Option<NumberType> {
        let labels = labels
            .iter()
            .map(|label| DeclaringLabel::Vertex(VertexLabelId::from_raw(*label)));
        DeclaredNumber::of(declared, PropertyId::from_raw(property), labels)
    }

    #[test]
    fn a_property_has_the_type_that_the_labels_of_its_element_agree_on() {
        let declared = [
            price(1, NumberType::Int64),
            price(2, NumberType::Float64),
            price(3, NumberType::Int64),
        ];
        assert_eq!(of(&declared, 1, &[1]), Some(NumberType::Int64));
        assert_eq!(of(&declared, 1, &[2, 9]), Some(NumberType::Float64));
        assert_eq!(of(&declared, 1, &[1, 3]), Some(NumberType::Int64));
        assert_eq!(of(&declared, 1, &[1, 2]), None, "they disagree");
        assert_eq!(of(&declared, 1, &[9]), None, "no label declares it");
        assert_eq!(of(&declared, 2, &[1]), None, "another property");
    }

    #[test]
    fn an_edge_label_is_not_the_vertex_label_of_the_same_number() {
        let edge = DeclaringLabel::Edge(EdgeLabelId::from_raw(1));
        let declared = [price(1, NumberType::Int64)];
        assert_eq!(
            DeclaredNumber::of(&declared, PropertyId::from_raw(1), [edge]),
            None
        );
    }
}
