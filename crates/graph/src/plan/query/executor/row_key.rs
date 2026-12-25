//! Rows as `DISTINCT` and the set operations tell them apart.

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};

use leaph_gql::GroupKey;

use super::super::row::PlanRow;
use super::PlanBinding;
use super::join::hash_plan_binding_for_join;

/// What a row binds, by name, for a `HashMap` or a `HashSet`.
///
/// Values are alike by the rule of `=`, as [`GroupKey`] has it, so 5 and 5.0 are one.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct RowKey(BTreeMap<String, BindingKey>);

impl From<&PlanRow> for RowKey {
    fn from(row: &PlanRow) -> Self {
        Self(
            row.iter()
                .map(|(name, binding)| (name.to_string(), BindingKey::from(binding)))
                .collect(),
        )
    }
}

#[derive(Clone, Debug)]
enum BindingKey {
    Value(GroupKey),
    /// An element of another shard, by its id.
    Carried(GroupKey),
    /// An element or a path of this shard, which is itself alone.
    Element(PlanBinding),
}

impl From<&PlanBinding> for BindingKey {
    fn from(binding: &PlanBinding) -> Self {
        match binding {
            PlanBinding::Value(value) => Self::Value(value.clone().into()),
            PlanBinding::Carried(element) => Self::Carried(element.element_id().clone().into()),
            element => Self::Element(element.clone()),
        }
    }
}

impl PartialEq for BindingKey {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Value(left), Self::Value(right))
            | (Self::Carried(left), Self::Carried(right)) => left == right,
            (Self::Element(left), Self::Element(right)) => left == right,
            _ => false,
        }
    }
}

impl Eq for BindingKey {}

impl Hash for BindingKey {
    fn hash<H: Hasher>(&self, hasher: &mut H) {
        match self {
            Self::Value(value) => {
                hasher.write_u8(0);
                value.hash(hasher);
            }
            Self::Carried(id) => {
                hasher.write_u8(1);
                id.hash(hasher);
            }
            Self::Element(binding) => {
                hasher.write_u8(2);
                hash_plan_binding_for_join(binding, hasher);
            }
        }
    }
}
