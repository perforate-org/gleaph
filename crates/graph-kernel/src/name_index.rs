//! The Router's label and property tables, indexed once per call for the shard's lookups.
//!
//! The Router sends [`ResolvedLabelTable`] and [`ResolvedPropertyTable`] as plain lists. A plan
//! that hands over whole elements carries every name of the graph, and a shard looks names up per
//! row, so it indexes each list by id and by name when the call arrives and refuses a list that
//! names one id or one name twice.

use crate::declared_number::DeclaredNumber;
use crate::entry::{EdgeInlinePropertyProfile, EdgeLabelId, PropertyId, VertexLabelId};
use crate::plan_exec::{
    ResolvedEdgeLabel, ResolvedLabelTable, ResolvedProperty, ResolvedPropertyTable,
    ResolvedVertexLabel,
};
use std::cmp::Ordering;

/// Which of the Router's name lists an error is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum NameList {
    /// [`ResolvedPropertyTable::properties`].
    Properties,
    /// [`ResolvedLabelTable::vertex`].
    VertexLabels,
    /// [`ResolvedLabelTable::edge`].
    EdgeLabels,
}

/// What is wrong with a name list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum NameClash {
    /// Two entries share an id.
    Id,
    /// Two entries share a name.
    Name,
}

/// A Router name list that names one id or one name twice.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the Router's {list:?} list repeats the {clash:?} of '{name}'")]
pub struct NameListError {
    list: NameList,
    clash: NameClash,
    name: String,
}

impl NameListError {
    /// The list the clash is in.
    #[must_use]
    pub const fn list(&self) -> NameList {
        self.list
    }

    /// Whether an id or a name repeats.
    #[must_use]
    pub const fn clash(&self) -> NameClash {
        self.clash
    }

    /// The name of the second entry of the clash.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// An entry of a Router name list.
trait Named {
    type Id: Ord + Copy;

    fn id(&self) -> Self::Id;

    fn name(&self) -> &str;
}

impl Named for ResolvedProperty {
    type Id = PropertyId;

    fn id(&self) -> PropertyId {
        self.id
    }

    fn name(&self) -> &str {
        &self.name
    }
}

impl Named for ResolvedVertexLabel {
    type Id = VertexLabelId;

    fn id(&self) -> VertexLabelId {
        self.id
    }

    fn name(&self) -> &str {
        &self.name
    }
}

impl Named for ResolvedEdgeLabel {
    type Id = EdgeLabelId;

    fn id(&self) -> EdgeLabelId {
        self.id
    }

    fn name(&self) -> &str {
        &self.name
    }
}

/// One name list sorted by id, with the positions of its entries in name order.
#[derive(Clone, Debug, PartialEq)]
struct Sorted<T> {
    by_id: Vec<T>,
    by_name: Vec<usize>,
}

impl<T> Default for Sorted<T> {
    fn default() -> Self {
        Self {
            by_id: Vec::new(),
            by_name: Vec::new(),
        }
    }
}

impl<T: Named> Sorted<T> {
    fn new(mut entries: Vec<T>, list: NameList) -> Result<Self, NameListError> {
        entries.sort_by_key(Named::id);
        let mut by_name: Vec<usize> = (0..entries.len()).collect();
        by_name.sort_by(|&left, &right| name_at(&entries, left).cmp(name_at(&entries, right)));
        let clash = |clash, at: Option<&T>| NameListError {
            list,
            clash,
            name: at.map_or_else(String::new, |entry| entry.name().to_owned()),
        };
        for (earlier, later) in entries.iter().zip(entries.iter().skip(1)) {
            if earlier.id() == later.id() {
                return Err(clash(NameClash::Id, Some(later)));
            }
        }
        for (&earlier, &later) in by_name.iter().zip(by_name.iter().skip(1)) {
            if name_at(&entries, earlier) == name_at(&entries, later) {
                return Err(clash(NameClash::Name, entries.get(later)));
            }
        }
        Ok(Self {
            by_id: entries,
            by_name,
        })
    }

    fn get(&self, id: T::Id) -> Option<&T> {
        let at = self.by_id.binary_search_by_key(&id, Named::id).ok()?;
        self.by_id.get(at)
    }

    fn named(&self, name: &str) -> Option<&T> {
        let at = self
            .by_name
            .binary_search_by(|&at| match self.by_id.get(at) {
                Some(entry) => entry.name().cmp(name),
                None => Ordering::Less,
            })
            .ok()?;
        self.by_id.get(*self.by_name.get(at)?)
    }
}

fn name_at<T: Named>(entries: &[T], at: usize) -> &str {
    entries.get(at).map_or("", Named::name)
}

/// The property names the Router resolved for one call, looked up by id or by name in
/// logarithmic time.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PropertyIndex {
    properties: Sorted<ResolvedProperty>,
    declared_numbers: Vec<DeclaredNumber>,
}

impl TryFrom<ResolvedPropertyTable> for PropertyIndex {
    type Error = NameListError;

    fn try_from(table: ResolvedPropertyTable) -> Result<Self, NameListError> {
        Ok(Self {
            properties: Sorted::new(table.properties, NameList::Properties)?,
            declared_numbers: table.declared_numbers,
        })
    }
}

impl PropertyIndex {
    /// The id of property `name`, or `None` when the Router resolved no such name.
    #[must_use]
    pub fn id(&self, name: &str) -> Option<PropertyId> {
        self.properties.named(name).map(|property| property.id)
    }

    /// The name of property `id`, or `None` when the Router resolved no such id.
    #[must_use]
    pub fn name(&self, id: PropertyId) -> Option<&str> {
        self.properties
            .get(id)
            .map(|property| property.name.as_str())
    }

    /// The number types that the graph type declares written properties with.
    #[must_use]
    pub fn declared_numbers(&self) -> &[DeclaredNumber] {
        &self.declared_numbers
    }

    /// Every resolved property as `(id, name)`, in id order.
    pub fn iter(&self) -> impl Iterator<Item = (PropertyId, &str)> {
        self.properties
            .by_id
            .iter()
            .map(|property| (property.id, property.name.as_str()))
    }
}

/// The vertex and edge labels the Router resolved for one call, looked up by id or by name in
/// logarithmic time.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LabelIndex {
    vertex: Sorted<ResolvedVertexLabel>,
    edge: Sorted<ResolvedEdgeLabel>,
}

impl TryFrom<ResolvedLabelTable> for LabelIndex {
    type Error = NameListError;

    fn try_from(table: ResolvedLabelTable) -> Result<Self, NameListError> {
        Ok(Self {
            vertex: Sorted::new(table.vertex, NameList::VertexLabels)?,
            edge: Sorted::new(table.edge, NameList::EdgeLabels)?,
        })
    }
}

impl LabelIndex {
    /// The id of vertex label `name`.
    #[must_use]
    pub fn vertex_id(&self, name: &str) -> Option<VertexLabelId> {
        self.vertex.named(name).map(|label| label.id)
    }

    /// The name of vertex label `id`.
    #[must_use]
    pub fn vertex_name(&self, id: VertexLabelId) -> Option<&str> {
        self.vertex.get(id).map(|label| label.name.as_str())
    }

    /// The Router's entry of edge label `id`.
    #[must_use]
    pub fn edge(&self, id: EdgeLabelId) -> Option<&ResolvedEdgeLabel> {
        self.edge.get(id)
    }

    /// The Router's entry of edge label `name`.
    #[must_use]
    pub fn edge_named(&self, name: &str) -> Option<&ResolvedEdgeLabel> {
        self.edge.named(name)
    }

    /// Every edge label, in id order.
    #[must_use]
    pub fn edges(&self) -> &[ResolvedEdgeLabel] {
        &self.edge.by_id
    }

    /// The inline property profile of edge label `id`.
    #[must_use]
    pub fn edge_inline_property_profile(
        &self,
        id: EdgeLabelId,
    ) -> Option<&EdgeInlinePropertyProfile> {
        self.edge(id).map(|entry| &entry.inline_property_profile)
    }

    /// The edge labels that keep inline property bytes, in id order.
    #[must_use]
    pub fn edge_label_ids_with_nonzero_inline_property_bytes(&self) -> Vec<EdgeLabelId> {
        self.edges()
            .iter()
            .filter(|entry| entry.inline_property_profile.required_byte_width() > 0)
            .map(|entry| entry.id)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn property(name: &str, id: u32) -> ResolvedProperty {
        ResolvedProperty {
            name: name.to_owned(),
            id: PropertyId::from_raw(id),
        }
    }

    fn index(properties: Vec<ResolvedProperty>) -> Result<PropertyIndex, NameListError> {
        PropertyIndex::try_from(ResolvedPropertyTable {
            properties,
            declared_numbers: vec![],
        })
    }

    #[test]
    fn finds_every_entry_by_id_and_by_name() -> Result<(), NameListError> {
        let entries: Vec<(String, u32)> = (0..300u32)
            .map(|i| (format!("p{}", (i * 7919) % 1000), (i + 1) * 3))
            .collect();
        let index = index(
            entries
                .iter()
                .rev()
                .map(|(name, id)| property(name, *id))
                .collect(),
        )?;
        for (name, id) in &entries {
            assert_eq!(index.id(name), Some(PropertyId::from_raw(*id)));
            assert_eq!(index.name(PropertyId::from_raw(*id)), Some(name.as_str()));
        }
        assert_eq!(index.id("absent"), None);
        assert_eq!(index.name(PropertyId::from_raw(2)), None);
        Ok(())
    }

    #[test]
    fn refuses_a_repeated_id_or_name() {
        let repeated_id = index(vec![property("a", 1), property("b", 1)]);
        assert_eq!(
            repeated_id.map_err(|error| (error.list(), error.clash())),
            Err((NameList::Properties, NameClash::Id))
        );
        let repeated_name = index(vec![property("a", 1), property("a", 2)]);
        assert_eq!(
            repeated_name.map_err(|error| (error.clash(), error.name().to_owned())),
            Err((NameClash::Name, "a".to_owned()))
        );
    }

    #[test]
    fn indexes_both_label_lists() -> Result<(), NameListError> {
        let labels = LabelIndex::try_from(ResolvedLabelTable {
            vertex: vec![
                ResolvedVertexLabel {
                    name: "Person".to_owned(),
                    id: VertexLabelId::from_raw(2),
                },
                ResolvedVertexLabel {
                    name: "City".to_owned(),
                    id: VertexLabelId::from_raw(1),
                },
            ],
            edge: vec![ResolvedEdgeLabel::new(
                "LIVES_IN",
                EdgeLabelId::from_raw(4),
                EdgeInlinePropertyProfile::no_inline_property(),
            )],
        })?;
        assert_eq!(labels.vertex_id("Person"), Some(VertexLabelId::from_raw(2)));
        assert_eq!(labels.vertex_name(VertexLabelId::from_raw(1)), Some("City"));
        assert_eq!(
            labels.edge_named("LIVES_IN").map(|edge| edge.id),
            Some(EdgeLabelId::from_raw(4))
        );
        assert!(labels.edge(EdgeLabelId::from_raw(5)).is_none());
        Ok(())
    }
}
