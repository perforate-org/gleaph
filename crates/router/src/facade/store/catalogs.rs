//! Federated label and property resolution catalogs (ADR 0018 graph-scoped vocabulary).

use super::super::stable::{
    ROUTER_CONSTRAINT_NAME_CATALOG, ROUTER_EDGE_INLINE_PROPERTY_PROFILES,
    ROUTER_EDGE_LABEL_CATALOG, ROUTER_PROPERTY_CATALOG, ROUTER_VERTEX_LABEL_CATALOG,
};
use crate::facade::auth;
use crate::facade::stable::constraint_catalog::{
    self as constraint_store, ConstraintDefRecord, ConstraintLifecycle, UniqueEnforcementStrategy,
};
use crate::facade::stable::constraint_name_catalog::{
    intern_constraint_name, lookup_constraint_name_id,
};
use crate::facade::stable::edge_inline_property_profiles::{
    EdgeInlinePropertyProfileStoreError, EdgeInlinePropertySchemaRecord, InlineScalarType,
    InlineStructFieldSpec, InlineStructLayout,
};
use crate::facade::stable::graph_catalog::{
    catalog_error_to_router, list_live_shards_for_graph_id, resolve_registered_graph_id,
};
use crate::facade::stable::indexed_catalog::edge_index_uses_property_label;
use crate::facade::stable::reservation_catalog::ProofShard;
use crate::state::RouterError;
use crate::types::{EdgeLabelId, PropertyId, VertexLabelId};
use candid::Principal;
use gleaph_gql_integration::number_type::number_type;
use gleaph_graph_kernel::declared_number::{DeclaredNumber, DeclaringLabel};
use gleaph_graph_kernel::entry::{EdgeInlinePropertyProfile, GraphId};
use gleaph_graph_kernel::plan_exec::{
    EndpointOrientation, ResolvedEdgeEndpoints, ResolvedEdgeLabel, ResolvedInlineSchema,
    ResolvedLabelTable, ResolvedProperty, ResolvedPropertyTable, ResolvedVertexColumn,
    ResolvedVertexLabel,
};
use leaph_gql::ast::{EdgeTypeDef, GraphTypeDefinition, GraphTypeElement, KeyLabelSet, ValueType};
use leaph_gql::type_check::{
    GraphTypePropertySchema, PropertySchema, collect_graph_type_vocabulary,
};
use leaph_gql_planner::plan::{PlanOp, RemovePlanItem};
use leaph_gql_planner::{LabelUseIntent, PhysicalPlan, PropertyNameUse, PropertyUseIntent};

use super::{RouterStore, validate_metadata_name};
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

/// One unique constraint to declare on a label: its name and the property it covers (ADR 0030).
#[derive(Clone, Copy, Debug)]
pub(crate) struct UniqueKey<'a> {
    pub name: &'a str,
    pub property: &'a str,
}

/// Whether a unique constraint can be declared (ADR 0030).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Admission {
    /// No constraint has the name; declaring it changes the catalog.
    New,
    /// An active constraint already has the name, and `IF NOT EXISTS` keeps it.
    Declared,
}

fn map_edge_inline_property_profile_err(err: EdgeInlinePropertyProfileStoreError) -> RouterError {
    RouterError::InvalidArgument(err.to_string())
}

/// ADR 0034: conflict-class profile-store failures surface as
/// `RouterError::Conflict` on the read-only preflight path (the pinned E2E
/// contract is `Conflict` for conflicting inline re-declarations); validity-class
/// failures stay `InvalidArgument`.
fn map_edge_inline_property_conflict_err(err: EdgeInlinePropertyProfileStoreError) -> RouterError {
    match err {
        EdgeInlinePropertyProfileStoreError::InlineSchemaConflict(_) => {
            RouterError::Conflict(err.to_string())
        }
        other => map_edge_inline_property_profile_err(other),
    }
}

enum InlineSchema {
    Scalar { scalar_type: InlineScalarType },
    Struct { fields: Vec<InlineStructFieldSpec> },
}

const MAX_INLINE_RECORD_DEPTH: usize = 4;

fn flatten_inline_record_fields(
    prefix: &str,
    fields: &[leaph_gql::ast::RecordFieldType],
    depth: usize,
    output: &mut Vec<InlineStructFieldSpec>,
) -> Result<(), RouterError> {
    if depth > MAX_INLINE_RECORD_DEPTH {
        return Err(RouterError::InvalidArgument(format!(
            "INLINE RECORD nesting exceeds maximum depth {MAX_INLINE_RECORD_DEPTH}"
        )));
    }
    for field in fields {
        let name = if prefix.is_empty() {
            field.name.clone()
        } else {
            format!("{prefix}.{}", field.name)
        };
        match &field.value_type {
            ValueType::Record { fields, .. } => {
                flatten_inline_record_fields(&name, fields, depth + 1, output)?;
            }
            value_type => output.push(InlineStructFieldSpec {
                name,
                scalar_type: inline_scalar_type(value_type)?,
            }),
        }
    }
    Ok(())
}

fn edge_schema_keys(edge: &EdgeTypeDef) -> Vec<String> {
    schema_labels(edge.label_set.as_ref(), edge.name.as_ref())
}

/// The labels an element of a type has: the ones it lists, else its type's name.
fn schema_labels(label_set: Option<&KeyLabelSet>, name: Option<&String>) -> Vec<String> {
    match label_set {
        Some(set) if !set.labels.is_empty() => set.labels.clone(),
        _ => name.cloned().into_iter().collect(),
    }
}

fn inline_scalar_type(value_type: &ValueType) -> Result<InlineScalarType, RouterError> {
    let value_type = match value_type {
        ValueType::NotNull(inner) => inner.as_ref(),
        value_type => value_type,
    };
    let scalar = match value_type {
        ValueType::Uint8 { .. } => InlineScalarType::U8,
        ValueType::Uint16 { .. } => InlineScalarType::U16,
        ValueType::Uint32 { .. } => InlineScalarType::U32,
        ValueType::Uint64 { .. } => InlineScalarType::U64,
        ValueType::Uint128 { .. } => InlineScalarType::U128,
        ValueType::Int8 { .. } => InlineScalarType::I8,
        ValueType::Int16 { .. } => InlineScalarType::I16,
        ValueType::Int32 { .. } => InlineScalarType::I32,
        ValueType::Int64 { .. } => InlineScalarType::I64,
        ValueType::Int128 { .. } => InlineScalarType::I128,
        ValueType::Float16 { .. } => InlineScalarType::F16,
        ValueType::Float32 { .. } => InlineScalarType::F32,
        ValueType::Float64 { .. } => InlineScalarType::F64,
        ValueType::ExtensionType { name } if name.parts.len() == 1 => {
            InlineScalarType::from_ddl_name(&name.parts[0]).ok_or_else(|| {
                RouterError::InvalidArgument(format!(
                    "unsupported INLINE scalar type `{}`",
                    name.parts[0]
                ))
            })?
        }
        _ => {
            return Err(RouterError::InvalidArgument(
                "INLINE requires a fixed-width scalar type or a fixed-size RECORD".into(),
            ));
        }
    };
    Ok(scalar)
}

/// The scalar type of each node property `definition` declares `INLINE`, by name: the column
/// its values live in on every shard (ADR 0150).
///
/// # Errors
///
/// [`RouterError::InvalidArgument`] when such a property is not a fixed-width scalar of at most
/// [`MAX_VERTEX_COLUMN_BYTES`](gleaph_graph_kernel::entry::MAX_VERTEX_COLUMN_BYTES), or when two
/// node types declare it `INLINE` with different types: a property has one column.
pub(crate) fn vertex_column_types(
    definition: &GraphTypeDefinition,
) -> Result<BTreeMap<String, InlineScalarType>, RouterError> {
    let mut columns = BTreeMap::new();
    let nodes = definition
        .elements
        .iter()
        .filter_map(|element| match element {
            GraphTypeElement::Node(node) => Some(node),
            GraphTypeElement::Edge(_) => None,
        });
    for property in nodes.flat_map(|node| &node.properties).filter(|p| p.inline) {
        let scalar = inline_scalar_type(&property.value_type).map_err(|_| {
            RouterError::InvalidArgument(format!(
                "node property `{}` is declared INLINE but is not a fixed-width scalar",
                property.name
            ))
        })?;
        let width = usize::from(scalar.edge_inline_property_profile().required_byte_width());
        if width > gleaph_graph_kernel::entry::MAX_VERTEX_COLUMN_BYTES {
            return Err(RouterError::InvalidArgument(format!(
                "node property `{}` is declared INLINE but is {width} bytes wide; a node column \
                 holds at most {} bytes",
                property.name,
                gleaph_graph_kernel::entry::MAX_VERTEX_COLUMN_BYTES
            )));
        }
        match columns.entry(property.name.clone()) {
            Entry::Vacant(entry) => {
                entry.insert(scalar);
            }
            Entry::Occupied(entry) if *entry.get() != scalar => {
                return Err(RouterError::InvalidArgument(format!(
                    "node property `{}` is declared INLINE with two types",
                    property.name
                )));
            }
            Entry::Occupied(_) => {}
        }
    }
    Ok(columns)
}

impl RouterStore {
    /// Resolve the names carried by the ordered public edge wire without interning anything.
    /// Ordered admission must be read-only until the mutation reservation owns the request.
    #[allow(
        dead_code,
        reason = "wired into the ordered public admission endpoint in the next slice"
    )]
    pub(crate) fn resolve_ordered_edge_catalogs(
        &self,
        graph_id: GraphId,
        edge_label_names: impl IntoIterator<Item = Option<String>>,
        property_names: impl IntoIterator<Item = String>,
    ) -> Result<(ResolvedLabelTable, ResolvedPropertyTable), RouterError> {
        let mut labels = ResolvedLabelTable::default();
        for name in edge_label_names.into_iter().flatten() {
            validate_metadata_name(&name)?;
            if labels.edge.iter().any(|entry| entry.name == name) {
                continue;
            }
            let id = self.lookup_edge_label_id(graph_id, &name)?;
            let (profile, inline_schema) =
                self.lookup_edge_inline_property_profile_and_inline_schema(graph_id, id);
            labels.edge.push(ResolvedEdgeLabel::with_inline_schema(
                name,
                id,
                profile,
                inline_schema,
            ));
        }
        self.resolve_edge_endpoints(graph_id, &mut labels, false)?;

        let mut properties = ResolvedPropertyTable::default();
        for name in property_names {
            validate_metadata_name(&name)?;
            if properties.properties.iter().any(|entry| entry.name == name) {
                continue;
            }
            let id = self.lookup_property_id(graph_id, &name)?;
            properties.properties.push(ResolvedProperty { name, id });
        }
        self.declare_numbers(graph_id, &mut properties)?;
        Ok((labels, properties))
    }

    /// Resolve the names carried by the ordered public vertex wire without interning anything.
    #[allow(
        dead_code,
        reason = "wired into the ordered public vertex admission endpoint in the next slice"
    )]
    pub(crate) fn resolve_ordered_vertex_catalogs(
        &self,
        graph_id: GraphId,
        vertex_label_names: impl IntoIterator<Item = String>,
        property_names: impl IntoIterator<Item = String>,
    ) -> Result<(ResolvedLabelTable, ResolvedPropertyTable), RouterError> {
        let mut labels = ResolvedLabelTable::default();
        for name in vertex_label_names {
            validate_metadata_name(&name)?;
            if labels.vertex.iter().any(|entry| entry.name == name) {
                continue;
            }
            labels.vertex.push(ResolvedVertexLabel {
                id: self.lookup_vertex_label_id(graph_id, &name)?,
                name,
            });
        }
        let mut properties = ResolvedPropertyTable::default();
        for name in property_names {
            validate_metadata_name(&name)?;
            if properties.properties.iter().any(|entry| entry.name == name) {
                continue;
            }
            properties.properties.push(ResolvedProperty {
                id: self.lookup_property_id(graph_id, &name)?,
                name,
            });
        }
        self.declare_numbers(graph_id, &mut properties)?;
        Ok((labels, properties))
    }

    /// Resolve both vocabularies for a mixed ordered batch without mutating the catalogs.
    pub(crate) fn resolve_ordered_mixed_catalogs(
        &self,
        graph_id: GraphId,
        vertex_label_names: impl IntoIterator<Item = String>,
        edge_label_names: impl IntoIterator<Item = String>,
        property_names: impl IntoIterator<Item = String>,
    ) -> Result<(ResolvedLabelTable, ResolvedPropertyTable), RouterError> {
        let (vertex_labels, _) = self.resolve_ordered_vertex_catalogs(
            graph_id,
            vertex_label_names,
            std::iter::empty::<String>(),
        )?;
        let (edge_labels, _) = self.resolve_ordered_edge_catalogs(
            graph_id,
            edge_label_names.into_iter().map(Some),
            std::iter::empty::<String>(),
        )?;
        let mut labels = vertex_labels;
        labels.edge = edge_labels.edge;
        let mut properties = ResolvedPropertyTable::default();
        for name in property_names {
            validate_metadata_name(&name)?;
            if properties.properties.iter().any(|entry| entry.name == name) {
                continue;
            }
            properties.properties.push(ResolvedProperty {
                id: self.lookup_property_id(graph_id, &name)?,
                name,
            });
        }
        self.declare_numbers(graph_id, &mut properties)?;
        Ok((labels, properties))
    }

    pub(crate) fn commit_intern_graph_type_vocabulary(
        graph_id: GraphId,
        def: &GraphTypeDefinition,
    ) -> Result<(), RouterError> {
        let vocabulary = collect_graph_type_vocabulary(def);
        for name in &vocabulary.vertex_labels {
            validate_metadata_name(name)?;
            Self::commit_intern_vertex_label_name(graph_id, name)?;
        }
        for name in &vocabulary.edge_labels {
            validate_metadata_name(name)?;
            Self::commit_intern_edge_label_name(graph_id, name)?;
        }
        for name in &vocabulary.properties {
            validate_metadata_name(name)?;
            Self::commit_intern_property_name(graph_id, name)?;
        }
        Self::commit_graph_type_inline_schemas(graph_id, def)?;
        Ok(())
    }

    /// Read-only preflight for graph-type vocabulary and named inline schemas. Existing catalog
    /// ids are inspected without interning; missing names are safe because the commit will create
    /// their first profile. This prevents an inline schema conflict from being discovered only
    /// after the `GraphCatalog` binding has been inserted.
    pub(crate) fn preflight_graph_type_vocabulary(
        graph_id: GraphId,
        def: &GraphTypeDefinition,
    ) -> Result<(), RouterError> {
        for element in &def.elements {
            let GraphTypeElement::Edge(edge) = element else {
                continue;
            };
            let mut inline = edge.properties.iter().filter(|property| property.inline);
            let Some(property) = inline.next() else {
                continue;
            };
            if inline.next().is_some() {
                return Err(RouterError::InvalidArgument(format!(
                    "edge type `{}` declares more than one INLINE property",
                    edge.name.as_deref().unwrap_or("<unnamed>")
                )));
            }
            let labels = edge_schema_keys(edge);
            if labels.is_empty() {
                return Err(RouterError::InvalidArgument(
                    "an INLINE edge property requires an edge name or label".into(),
                ));
            }
            let Some(property_id) = ROUTER_PROPERTY_CATALOG
                .with_borrow(|catalog| catalog.get_id(graph_id, &property.name))
            else {
                // The property id is allocated during commit, so only an existing named schema on
                // one of the labels can conflict.
                for label in labels {
                    let Some(label_id) = ROUTER_EDGE_LABEL_CATALOG
                        .with_borrow(|catalog| catalog.get_id(graph_id, &label))
                    else {
                        continue;
                    };
                    let conflict = ROUTER_EDGE_INLINE_PROPERTY_PROFILES.with_borrow(|store| {
                        store
                            .get_record(graph_id, label_id)
                            .is_some_and(|record| record.is_named_inline())
                    });
                    if conflict {
                        return Err(RouterError::Conflict(format!(
                            "edge label `{label}` already has an incompatible inline schema"
                        )));
                    }
                }
                continue;
            };

            let proposed = match &property.value_type {
                ValueType::Record { fields, .. } => {
                    let mut flattened = Vec::new();
                    flatten_inline_record_fields("", fields, 0, &mut flattened)?;
                    let layout = InlineStructLayout::from_fields_with_record_bound(
                        flattened
                            .iter()
                            .map(|field| (field.name.clone(), field.scalar_type))
                            .collect(),
                        crate::facade::stable::edge_inline_property_profiles::
                            MAX_INLINE_STRUCT_RECORD_BYTES,
                    )
                    .map_err(|error| RouterError::InvalidArgument(error.to_string()))?;
                    EdgeInlinePropertySchemaRecord::InlineStruct {
                        property_id,
                        field_specs: layout.field_specs().to_vec(),
                    }
                }
                value_type => EdgeInlinePropertySchemaRecord::InlineScalar {
                    property_id,
                    scalar_type: inline_scalar_type(value_type)?,
                },
            };
            for label in labels {
                let Some(label_id) = ROUTER_EDGE_LABEL_CATALOG
                    .with_borrow(|catalog| catalog.get_id(graph_id, &label))
                else {
                    continue;
                };
                if matches!(
                    &proposed,
                    EdgeInlinePropertySchemaRecord::InlineStruct { .. }
                ) && edge_index_uses_property_label(graph_id, property_id, label_id.raw())
                {
                    return Err(RouterError::Conflict(format!(
                        "edge label `{label}` already has a property index on `{}`; inline struct field indexes are not supported",
                        property.name
                    )));
                }
                ROUTER_EDGE_INLINE_PROPERTY_PROFILES.with_borrow(|store| {
                    store
                        .validate_proposed_record(graph_id, label_id, &proposed)
                        .map_err(map_edge_inline_property_conflict_err)
                })?;
            }
        }
        Ok(())
    }

    fn commit_graph_type_inline_schemas(
        graph_id: GraphId,
        def: &GraphTypeDefinition,
    ) -> Result<(), RouterError> {
        let store = RouterStore::new();
        for element in &def.elements {
            let GraphTypeElement::Edge(edge) = element else {
                continue;
            };
            let inline = edge.properties.iter().filter(|property| property.inline);
            let mut inline = inline.peekable();
            let Some(property) = inline.next() else {
                continue;
            };
            if inline.next().is_some() {
                return Err(RouterError::InvalidArgument(format!(
                    "edge type `{}` declares more than one INLINE property",
                    edge.name.as_deref().unwrap_or("<unnamed>")
                )));
            }

            let labels = edge_schema_keys(edge);
            if labels.is_empty() {
                return Err(RouterError::InvalidArgument(
                    "an INLINE edge property requires an edge name or label".into(),
                ));
            }
            let schema = match &property.value_type {
                ValueType::Record { fields, .. } => {
                    let mut flattened = Vec::new();
                    flatten_inline_record_fields("", fields, 0, &mut flattened)?;
                    InlineSchema::Struct { fields: flattened }
                }
                value_type => InlineSchema::Scalar {
                    scalar_type: inline_scalar_type(value_type)?,
                },
            };

            for label in labels {
                match &schema {
                    InlineSchema::Scalar { scalar_type } => {
                        store.commit_set_edge_label_inline_scalar_schema(
                            graph_id,
                            &label,
                            &property.name,
                            *scalar_type,
                        )?;
                    }
                    InlineSchema::Struct { fields } => {
                        store.commit_set_edge_label_inline_struct_schema(
                            graph_id,
                            &label,
                            &property.name,
                            fields.clone(),
                        )?;
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn commit_intern_vertex_label_name(
        graph_id: GraphId,
        name: &str,
    ) -> Result<VertexLabelId, RouterError> {
        ROUTER_VERTEX_LABEL_CATALOG
            .with_borrow_mut(|catalog| catalog.get_or_insert(graph_id, name))
            .map_err(|e| catalog_error_to_router(e, "vertex label"))
    }

    pub(crate) fn commit_intern_edge_label_name(
        graph_id: GraphId,
        name: &str,
    ) -> Result<EdgeLabelId, RouterError> {
        let id = ROUTER_EDGE_LABEL_CATALOG
            .with_borrow_mut(|catalog| catalog.get_or_insert(graph_id, name))
            .map_err(|e| catalog_error_to_router(e, "edge label"))?;
        Self::commit_ensure_edge_label_inline_property_profile_default(graph_id, id)?;
        Ok(id)
    }

    pub(super) fn commit_ensure_edge_label_inline_property_profile_default(
        graph_id: GraphId,
        id: EdgeLabelId,
    ) -> Result<(), RouterError> {
        ROUTER_EDGE_INLINE_PROPERTY_PROFILES
            .with_borrow_mut(|store| store.insert_if_absent_no_inline_property(graph_id, id))
            .map_err(map_edge_inline_property_profile_err)
    }

    pub(crate) fn commit_set_edge_label_inline_scalar_schema(
        &self,
        graph_id: GraphId,
        edge_label_name: &str,
        property_name: &str,
        scalar_type: InlineScalarType,
    ) -> Result<(), RouterError> {
        validate_metadata_name(edge_label_name)?;
        validate_metadata_name(property_name)?;

        // --- preflight: every validation and capacity check is read-only ---
        let existing_label_id = self.lookup_edge_label_id(graph_id, edge_label_name).ok();
        let existing_property_id = self.lookup_property_id(graph_id, property_name).ok();

        if let Some(label_id) = existing_label_id
            && let Some(existing) = ROUTER_EDGE_INLINE_PROPERTY_PROFILES
                .with_borrow(|store| store.get_record(graph_id, label_id))
        {
            if let Some(property_id) = existing_property_id
                && let EdgeInlinePropertySchemaRecord::InlineScalar {
                    property_id: existing_pid,
                    scalar_type: existing_st,
                    ..
                } = existing
                && existing_pid == property_id
                && existing_st == scalar_type
            {
                return Ok(());
            }
            if existing.is_inline_scalar() {
                return Err(RouterError::Conflict(format!(
                    "edge label {edge_label_name} already has an inline scalar schema"
                )));
            }
            if existing.is_named_inline() {
                return Err(RouterError::Conflict(format!(
                    "edge label {edge_label_name} already has an inline struct schema"
                )));
            }
        }

        // Capacity preflight: prove id allocation will succeed before any mutation.
        if existing_label_id.is_none() {
            ROUTER_EDGE_LABEL_CATALOG
                .with_borrow(|catalog| catalog.peek_next_id(graph_id, edge_label_name))
                .map_err(|e| catalog_error_to_router(e, "edge label"))?;
        }
        if existing_property_id.is_none() {
            ROUTER_PROPERTY_CATALOG
                .with_borrow(|catalog| catalog.peek_next_id(graph_id, property_name))
                .map_err(|e| catalog_error_to_router(e, "property"))?;
        }

        // --- commit: idempotent intern + schema record write ---
        let label_id = Self::commit_intern_edge_label_name(graph_id, edge_label_name)?;
        let property_id = Self::commit_intern_property_name(graph_id, property_name)?;
        ROUTER_EDGE_INLINE_PROPERTY_PROFILES
            .with_borrow_mut(|store| {
                store.set_inline_scalar_schema(graph_id, label_id, property_id, scalar_type)
            })
            .map_err(map_edge_inline_property_profile_err)
    }

    pub(crate) fn commit_set_edge_label_inline_struct_schema(
        &self,
        graph_id: GraphId,
        edge_label_name: &str,
        property_name: &str,
        fields: Vec<InlineStructFieldSpec>,
    ) -> Result<(), RouterError> {
        validate_metadata_name(edge_label_name)?;
        validate_metadata_name(property_name)?;

        for InlineStructFieldSpec { name, .. } in &fields {
            validate_metadata_name(name)?;
        }

        // Validate the canonical layout before any catalog allocation.
        let declared: Vec<(String, InlineScalarType)> = fields
            .into_iter()
            .map(|InlineStructFieldSpec { name, scalar_type }| (name, scalar_type))
            .collect();
        let layout = InlineStructLayout::from_fields_with_record_bound(
            declared,
            crate::facade::stable::edge_inline_property_profiles::MAX_INLINE_STRUCT_RECORD_BYTES,
        )
        .map_err(|e| RouterError::InvalidArgument(e.to_string()))?;

        // --- preflight: every validation and capacity check is read-only ---
        let existing_label_id = self.lookup_edge_label_id(graph_id, edge_label_name).ok();
        let existing_property_id = self.lookup_property_id(graph_id, property_name).ok();

        if let Some(label_id) = existing_label_id
            && let Some(existing) = ROUTER_EDGE_INLINE_PROPERTY_PROFILES
                .with_borrow(|store| store.get_record(graph_id, label_id))
        {
            match existing {
                EdgeInlinePropertySchemaRecord::InlineStruct {
                    property_id: existing_pid,
                    field_specs: ref existing_specs,
                } if let Some(property_id) = existing_property_id
                    && existing_pid == property_id
                    && existing_specs == layout.field_specs() =>
                {
                    return Ok(());
                }
                EdgeInlinePropertySchemaRecord::InlineStruct { .. } => {
                    return Err(RouterError::Conflict(format!(
                        "edge label {edge_label_name} already has an inline struct schema"
                    )));
                }
                EdgeInlinePropertySchemaRecord::InlineScalar { .. } => {
                    return Err(RouterError::Conflict(format!(
                        "edge label {edge_label_name} already has an inline scalar schema"
                    )));
                }
                EdgeInlinePropertySchemaRecord::NoInline => {}
            }
        }

        if let Some(label_id) = existing_label_id
            && let Some(property_id) = existing_property_id
            && edge_index_uses_property_label(graph_id, property_id, label_id.raw())
        {
            return Err(RouterError::Conflict(format!(
                "edge label {edge_label_name} already has a property index on {property_name}; inline struct field indexes are not supported"
            )));
        }

        // Capacity preflight: prove id allocation will succeed before any mutation.
        if existing_label_id.is_none() {
            ROUTER_EDGE_LABEL_CATALOG
                .with_borrow(|catalog| catalog.peek_next_id(graph_id, edge_label_name))
                .map_err(|e| catalog_error_to_router(e, "edge label"))?;
        }
        if existing_property_id.is_none() {
            ROUTER_PROPERTY_CATALOG
                .with_borrow(|catalog| catalog.peek_next_id(graph_id, property_name))
                .map_err(|e| catalog_error_to_router(e, "property"))?;
        }
        for field in layout.field_specs() {
            let field_name = format!("{property_name}.{}", field.name);
            ROUTER_PROPERTY_CATALOG
                .with_borrow(|catalog| catalog.peek_next_id(graph_id, &field_name))
                .map_err(|e| catalog_error_to_router(e, "property"))?;
        }

        // --- commit: idempotent intern + schema record write ---
        let label_id = Self::commit_intern_edge_label_name(graph_id, edge_label_name)?;
        let property_id = Self::commit_intern_property_name(graph_id, property_name)?;
        for field in layout.field_specs() {
            Self::commit_intern_property_name(
                graph_id,
                &format!("{property_name}.{}", field.name),
            )?;
        }
        ROUTER_EDGE_INLINE_PROPERTY_PROFILES
            .with_borrow_mut(|store| {
                store.set_inline_struct_schema(graph_id, label_id, property_id, layout)
            })
            .map_err(map_edge_inline_property_profile_err)
    }

    fn lookup_edge_inline_property_profile_and_inline_schema(
        &self,
        graph_id: GraphId,
        id: EdgeLabelId,
    ) -> (EdgeInlinePropertyProfile, Option<ResolvedInlineSchema>) {
        ROUTER_EDGE_INLINE_PROPERTY_PROFILES
            .with_borrow(|store| store.get_profile_and_inline_schema(graph_id, id))
    }

    pub(crate) fn commit_intern_property_name(
        graph_id: GraphId,
        name: &str,
    ) -> Result<PropertyId, RouterError> {
        ROUTER_PROPERTY_CATALOG
            .with_borrow_mut(|catalog| catalog.get_or_insert(graph_id, name))
            .map_err(|e| catalog_error_to_router(e, "property"))
    }

    /// Interns vertex label `name` in the catalog of graph `logical_graph_name` and returns its id;
    /// an already interned name returns its existing label id (checked after authorization and name
    /// validation, so a lookup still needs `MANAGE_CATALOG`).
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::NotAuthorized`] when `caller` lacks `MANAGE_CATALOG`,
    /// [`RouterError::InvalidArgument`] when a name is empty or longer than
    /// `MAX_METADATA_NAME_BYTES`, and [`RouterError::NotFound`] when `logical_graph_name` is not a
    /// registered graph; [`RouterError::IdExhausted`] when the next id no longer fits
    /// [`VertexLabelId`]. The catalog's other failures (reserved id, id or name already mapped)
    /// would surface as [`RouterError::Conflict`] but cannot occur for a fresh name.
    pub fn admin_intern_vertex_label(
        &self,
        caller: Principal,
        logical_graph_name: &str,
        name: &str,
    ) -> Result<VertexLabelId, RouterError> {
        auth::require_cap(&caller, gleaph_auth::AdminCaps::MANAGE_CATALOG)?;
        validate_metadata_name(logical_graph_name)?;
        validate_metadata_name(name)?;
        let graph_id = resolve_registered_graph_id(logical_graph_name)?;
        Self::commit_intern_vertex_label_name(graph_id, name)
    }

    /// Interns edge label `name` in the catalog of graph `logical_graph_name` and returns its id;
    /// an already interned name returns its existing label id. Also gives the label the default
    /// no-inline-property profile if it has no inline-property record yet.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::NotAuthorized`] when `caller` lacks `MANAGE_CATALOG`,
    /// [`RouterError::InvalidArgument`] when a name is empty or longer than
    /// `MAX_METADATA_NAME_BYTES`, and [`RouterError::NotFound`] when `logical_graph_name` is not a
    /// registered graph; [`RouterError::IdExhausted`] when a new name would pass
    /// `EDGE_LABEL_CATALOG_MAX` or its id no longer fits the id type.
    pub fn admin_intern_edge_label(
        &self,
        caller: Principal,
        logical_graph_name: &str,
        name: &str,
    ) -> Result<EdgeLabelId, RouterError> {
        auth::require_cap(&caller, gleaph_auth::AdminCaps::MANAGE_CATALOG)?;
        validate_metadata_name(logical_graph_name)?;
        validate_metadata_name(name)?;
        let graph_id = resolve_registered_graph_id(logical_graph_name)?;
        Self::commit_intern_edge_label_name(graph_id, name)
    }

    /// Interns every property name of `names` in the catalog of graph `logical_graph_name` and
    /// returns their ids in the same order. Names interned before a failing one stay interned.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::NotAuthorized`] when `caller` lacks `MANAGE_CATALOG`,
    /// [`RouterError::InvalidArgument`] when a name is empty or too long, and
    /// [`RouterError::NotFound`] when `logical_graph_name` is not a registered graph;
    /// [`RouterError::IdExhausted`] when the catalog has no id left, and [`RouterError::Conflict`]
    /// on any other catalog failure.
    pub fn admin_intern_properties(
        &self,
        caller: Principal,
        logical_graph_name: &str,
        names: &[String],
    ) -> Result<Vec<PropertyId>, RouterError> {
        auth::require_cap(&caller, gleaph_auth::AdminCaps::MANAGE_CATALOG)?;
        validate_metadata_name(logical_graph_name)?;
        let graph_id = resolve_registered_graph_id(logical_graph_name)?;
        names
            .iter()
            .map(|name| {
                validate_metadata_name(name)?;
                Self::commit_intern_property_name(graph_id, name)
            })
            .collect()
    }

    /// The vertex label id interned for `name` in graph `graph_id`. Read-only: never interns.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::NotFound`] when `name` is not interned in graph `graph_id`.
    pub fn lookup_vertex_label_id(
        &self,
        graph_id: GraphId,
        name: &str,
    ) -> Result<VertexLabelId, RouterError> {
        ROUTER_VERTEX_LABEL_CATALOG
            .with_borrow(|catalog| catalog.get_id(graph_id, name))
            .ok_or_else(|| RouterError::NotFound(name.to_owned()))
    }

    /// The edge label id interned for `name` in graph `graph_id`. Read-only: never interns.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::NotFound`] when `name` is not interned in graph `graph_id`.
    pub fn lookup_edge_label_id(
        &self,
        graph_id: GraphId,
        name: &str,
    ) -> Result<EdgeLabelId, RouterError> {
        ROUTER_EDGE_LABEL_CATALOG
            .with_borrow(|catalog| catalog.get_id(graph_id, name))
            .ok_or_else(|| RouterError::NotFound(name.to_owned()))
    }

    /// The property id interned for `name` in graph `graph_id`. Read-only: never interns.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::NotFound`] when `name` is not interned in graph `graph_id`.
    pub fn lookup_property_id(
        &self,
        graph_id: GraphId,
        name: &str,
    ) -> Result<PropertyId, RouterError> {
        ROUTER_PROPERTY_CATALOG
            .with_borrow(|catalog| catalog.get_id(graph_id, name))
            .ok_or_else(|| RouterError::NotFound(name.to_owned()))
    }

    /// The vertex label name interned under `label_id` in graph `graph_id`.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::NotFound`] when `label_id` is not interned in graph `graph_id`.
    pub fn reverse_vertex_label_name(
        &self,
        graph_id: GraphId,
        label_id: VertexLabelId,
    ) -> Result<String, RouterError> {
        ROUTER_VERTEX_LABEL_CATALOG
            .with_borrow(|catalog| catalog.get_name(graph_id, label_id))
            .ok_or_else(|| RouterError::NotFound(format!("vertex label id {}", label_id.raw())))
    }

    /// The edge label name interned under `label_id` in graph `graph_id`.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::NotFound`] when `label_id` is not interned in graph `graph_id`.
    pub fn reverse_edge_label_name(
        &self,
        graph_id: GraphId,
        label_id: EdgeLabelId,
    ) -> Result<String, RouterError> {
        ROUTER_EDGE_LABEL_CATALOG
            .with_borrow(|catalog| catalog.get_name(graph_id, label_id))
            .ok_or_else(|| RouterError::NotFound(format!("edge label id {}", label_id.raw())))
    }

    /// The property name interned under `property_id` in graph `graph_id`.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::NotFound`] when `property_id` is not interned in graph `graph_id`.
    pub fn reverse_property_name(
        &self,
        graph_id: GraphId,
        property_id: PropertyId,
    ) -> Result<String, RouterError> {
        ROUTER_PROPERTY_CATALOG
            .with_borrow(|catalog| catalog.get_name(graph_id, property_id))
            .ok_or_else(|| RouterError::NotFound(format!("property id {}", property_id.raw())))
    }

    /// The read-only preflight of [`Self::create_unique_constraint`]: whether the constraint is
    /// new (and can be declared now) or, under `if_not_exists`, already declared. Every check that
    /// can refuse the declaration runs here, so a caller that must change another catalog first
    /// (SQL `CREATE TABLE … PRIMARY KEY`, ADR 0145) can refuse before that change.
    pub(crate) fn admit_unique_constraint(
        &self,
        graph_id: GraphId,
        constraint_name: &str,
        if_not_exists: bool,
        label: &str,
        property: &str,
    ) -> Result<Admission, RouterError> {
        validate_metadata_name(constraint_name)?;
        validate_metadata_name(label)?;
        validate_metadata_name(property)?;

        if let Some(id) = lookup_constraint_name_id(graph_id, constraint_name)
            && let Some(record) =
                constraint_store::find_unique_constraint_any_lifecycle(graph_id, id)
        {
            match record.state {
                // ADR 0030: the same `ConstraintNameId` is reused after `Removed`, so a
                // re-CREATE must wait until the drop-drain completion gate has purged every
                // reservation and pending effect for the id. Until then, reject transiently — even
                // under IF NOT EXISTS, since the name is being removed, not "already present".
                ConstraintLifecycle::Dropping => {
                    return Err(RouterError::Conflict(format!(
                        "constraint {constraint_name} is being dropped; retry after cleanup completes"
                    )));
                }
                ConstraintLifecycle::Active => {
                    if if_not_exists {
                        return Ok(Admission::Declared);
                    }
                    return Err(RouterError::Conflict(format!(
                        "constraint already exists: {constraint_name}"
                    )));
                }
            }
        }

        if self.lookup_vertex_label_id(graph_id, label).is_ok() {
            return Err(RouterError::Conflict(format!(
                "uniqueness constraint requires a brand-new vertex label; '{label}' already exists (ADR 0030 declare-on-empty)"
            )));
        }

        // Capacity preflight: prove every id allocation the commit performs will succeed, so the
        // no-await region cannot fail after interning the property or label. `peek_next_id` is
        // read-only and returns the same error `get_or_insert` would on exhaustion.
        ROUTER_PROPERTY_CATALOG
            .with_borrow(|catalog| catalog.peek_next_id(graph_id, property))
            .map_err(|e| catalog_error_to_router(e, "property"))?;
        ROUTER_VERTEX_LABEL_CATALOG
            .with_borrow(|catalog| catalog.peek_next_id(graph_id, label))
            .map_err(|e| catalog_error_to_router(e, "vertex label"))?;
        ROUTER_CONSTRAINT_NAME_CATALOG
            .with_borrow(|catalog| catalog.peek_next_id(graph_id, constraint_name))
            .map_err(|e| catalog_error_to_router(e, "constraint"))?;

        Ok(Admission::New)
    }

    /// Declares a vertex single-property uniqueness constraint (ADR 0030, first cut).
    ///
    /// Declare-on-empty contract: the target label must be brand-new — never interned in this
    /// graph's vertex label catalog. Labels intern only on DML `CreateIfMissing` (read plans
    /// never intern), so an absent label structurally guarantees an empty domain. An already
    /// interned label is always rejected, even at live count 0, including admin/graph-type
    /// interned labels and labels left behind by a prior `DROP CONSTRAINT` (re-enablement on a
    /// populated label is deferred to the future validate path).
    ///
    /// Label, property, and constraint registration happen in one no-`await` region; every
    /// validation runs first in the read-only preflight, so a rejected `CREATE` leaves no
    /// partial label/property/constraint state. Id-exhaustion is part of that preflight: each
    /// catalog the commit will allocate from is capacity-checked via `peek_next_id` before the
    /// first mutation, so the commit region cannot fail half-way and strand a label/property/name.
    // ADR 0030: published — reached from `CREATE CONSTRAINT` DDL (`gql::run_gql`) and from the
    // `pocket-ic-e2e` declaration seam. Enforces the declare-on-empty (brand-new-label) contract.
    pub(crate) fn create_unique_constraint(
        &self,
        graph_id: GraphId,
        constraint_name: &str,
        if_not_exists: bool,
        label: &str,
        property: &str,
    ) -> Result<(), RouterError> {
        // --- preflight (read-only): all validation completes before any mutation ---
        if self.admit_unique_constraint(
            graph_id,
            constraint_name,
            if_not_exists,
            label,
            property,
        )? == Admission::Declared
        {
            return Ok(());
        }

        self.commit_unique_constraints(
            graph_id,
            label,
            &[UniqueKey {
                name: constraint_name,
                property,
            }],
        )
    }

    /// Admits several unique constraints on one brand-new vertex `label` at once (a SQL table
    /// with a primary key and `UNIQUE` columns, ADR 0145): refuses, before anything changes, a
    /// constraint whose name is taken or whose label is not brand-new. Each is admitted against
    /// the catalog as it is before any of them, since the first one interns the label.
    pub(crate) fn admit_unique_constraints(
        &self,
        graph_id: GraphId,
        label: &str,
        keys: &[UniqueKey<'_>],
    ) -> Result<(), RouterError> {
        for (at, key) in keys.iter().enumerate() {
            if keys.iter().take(at).any(|earlier| earlier.name == key.name) {
                return Err(RouterError::Conflict(format!(
                    "constraint {} is declared twice",
                    key.name
                )));
            }
            self.admit_unique_constraint(graph_id, key.name, false, label, key.property)?;
        }
        Ok(())
    }

    /// Registers constraints on `label` that [`Self::admit_unique_constraints`] admitted; also
    /// the commit of [`Self::create_unique_constraint`].
    ///
    /// A caller that changes the graph type between the two (SQL `CREATE TABLE`, ADR 0145) must
    /// do so without an `await`, so nothing else names the label in between; the graph type
    /// change itself interns the label.
    pub(crate) fn commit_unique_constraints(
        &self,
        graph_id: GraphId,
        label: &str,
        keys: &[UniqueKey<'_>],
    ) -> Result<(), RouterError> {
        // ADR 0030: freeze the enforcement strategy at CREATE from the same live-shard
        // definition dispatch uses. A graph with exactly one live (index-attached) shard enforces
        // graph-wide uniqueness entirely inside that one shard's local table (the `ShardLocalGlobal`
        // fast path); any other topology uses the federated TCC path. The owning shard's full
        // identity (`shard_id` + `graph_canister`) is pinned via `ProofShard` so shard-id reuse
        // cannot later mis-route enforcement or DROP purge. Read-only, so it stays outside the
        // no-await commit region below.
        let live_shards = list_live_shards_for_graph_id(graph_id)?;
        let (strategy, owning_shard) = match live_shards.as_slice() {
            [only] => (
                UniqueEnforcementStrategy::ShardLocalGlobal,
                Some(ProofShard::new(only.shard_id, only.graph_canister)),
            ),
            _ => (UniqueEnforcementStrategy::FederatedTcc, None),
        };

        // --- commit (single no-await region, all-or-nothing) ---
        let vertex_label_id = Self::commit_intern_vertex_label_name(graph_id, label)?;
        for key in keys {
            let property_id = Self::commit_intern_property_name(graph_id, key.property)?;
            let constraint_name_id = intern_constraint_name(graph_id, key.name)?;
            constraint_store::create_unique_constraint(
                graph_id,
                constraint_name_id,
                ConstraintDefRecord::new_active(
                    vertex_label_id,
                    property_id,
                    strategy,
                    owning_shard.clone(),
                ),
                false,
            )?;
        }
        Ok(())
    }

    /// Initiates `DROP CONSTRAINT` (ADR 0030): synchronously flips the constraint
    /// `Active → Dropping` and returns immediately. The actual cleanup — draining every reservation
    /// and pending unique effect keyed by the dropped `ConstraintNameId`, then deleting the record
    /// (`Removed`) — runs asynchronously in the drop-drain recovery lane ([`crate::constraint_drop`]).
    ///
    /// While `Dropping`, the constraint is inactive for new acquires (new INSERTs proceed
    /// unconstrained) but still captures `Release` effects, and a same-name re-CREATE is rejected
    /// (`Conflict`) until the completion gate proves the id is safe to reuse. Idempotent on a
    /// constraint already `Dropping`; with `if_exists`, an absent constraint is a no-op.
    pub(crate) fn begin_drop_unique_constraint(
        &self,
        graph_id: GraphId,
        constraint_name: &str,
        if_exists: bool,
    ) -> Result<(), RouterError> {
        validate_metadata_name(constraint_name)?;
        let Some(id) = lookup_constraint_name_id(graph_id, constraint_name) else {
            if if_exists {
                return Ok(());
            }
            return Err(RouterError::NotFound(constraint_name.to_owned()));
        };
        constraint_store::begin_drop(graph_id, id, if_exists, super::ic_time_ns())?;
        Ok(())
    }

    /// Initiates `DROP CONSTRAINT` (as [`Self::begin_drop_unique_constraint`] does) for every
    /// active unique constraint on vertex `label`, or only on its `property` when one is given:
    /// what a dropped SQL table or column retires (ADR 0145). Returns how many it initiated; a
    /// label or property never interned has none.
    pub(crate) fn begin_drop_unique_constraints_on(
        &self,
        graph_id: GraphId,
        label: &str,
        property: Option<&str>,
    ) -> Result<usize, RouterError> {
        let Ok(label_id) = self.lookup_vertex_label_id(graph_id, label) else {
            return Ok(0);
        };
        let property_id = match property {
            Some(name) => match self.lookup_property_id(graph_id, name) {
                Ok(id) => Some(id),
                Err(_) => return Ok(0),
            },
            None => None,
        };
        let now_ns = super::ic_time_ns();
        let mut initiated = 0;
        for (on_label, on_property, name_id) in
            constraint_store::active_constrained_properties_for_graph(graph_id)
        {
            if on_label == label_id && property_id.is_none_or(|id| id == on_property) {
                constraint_store::begin_drop(graph_id, name_id, true, now_ns)?;
                initiated += 1;
            }
        }
        Ok(initiated)
    }

    /// Resolves every vertex and edge label `plans` use into ids for graph `graph_id`: labels a
    /// plan only reads must already exist, labels it may create are interned. Edge entries carry
    /// their inline property profile, and the table also lists every edge label
    /// with inline property bytes so predicates on them can be fused.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::InvalidArgument`] when a label name is empty or too long,
    /// [`RouterError::NotFound`] when a read-only label is not interned,
    /// and [`RouterError::IdExhausted`] or [`RouterError::Conflict`] when interning fails.
    pub fn resolve_plan_labels(
        &self,
        graph_id: GraphId,
        plans: &[PhysicalPlan],
    ) -> Result<ResolvedLabelTable, RouterError> {
        let mut out = ResolvedLabelTable::default();
        for plan in plans {
            let uses = plan.label_uses();
            for (name, intent) in uses.node_labels {
                validate_metadata_name(&name)?;
                let id = match intent {
                    LabelUseIntent::ReadExisting => self.lookup_vertex_label_id(graph_id, &name)?,
                    LabelUseIntent::CreateIfMissing => {
                        Self::commit_intern_vertex_label_name(graph_id, &name)?
                    }
                };
                if !out.vertex.iter().any(|entry| entry.name == name.as_ref()) {
                    out.vertex.push(ResolvedVertexLabel {
                        name: name.to_string(),
                        id,
                    });
                }
            }
            for (name, intent) in uses.edge_labels {
                validate_metadata_name(&name)?;
                let id = match intent {
                    LabelUseIntent::ReadExisting => self.lookup_edge_label_id(graph_id, &name)?,
                    LabelUseIntent::CreateIfMissing => {
                        Self::commit_intern_edge_label_name(graph_id, &name)?
                    }
                };
                if !out.edge.iter().any(|entry| entry.name == name.as_ref()) {
                    let (profile, inline_schema) =
                        self.lookup_edge_inline_property_profile_and_inline_schema(graph_id, id);
                    out.edge.push(ResolvedEdgeLabel::with_inline_schema(
                        name.to_string(),
                        id,
                        profile,
                        inline_schema,
                    ));
                }
            }
        }
        if plans
            .iter()
            .any(|plan| plan.property_uses().names == PropertyNameUse::Every)
        {
            self.add_every_label(graph_id, &mut out)?;
        }
        self.enrich_edge_labels_for_predicate_fusion(graph_id, &mut out)?;
        let removes_labels = plans.iter().any(|plan| {
            plan.ops().iter().any(|op| {
                matches!(op, PlanOp::RemoveProperties { items }
                    if items.iter().any(|item| matches!(item, RemovePlanItem::Label { .. })))
            })
        });
        self.resolve_edge_endpoints(graph_id, &mut out, removes_labels)?;
        Ok(out)
    }

    /// Gives every edge label of `table` the endpoints the graph's type allows it, so the shard
    /// can refuse a write that leaves an edge between vertices its type does not connect. When
    /// the plans take labels off vertices (`removes_labels`), the table also lists every edge
    /// label the type constrains, since taking a label off a vertex can break an edge of any of
    /// them. A graph without a type constrains nothing.
    ///
    /// # Errors
    ///
    /// Returns the error of reading the graph type, or of resolving an endpoint label or an edge
    /// label it names.
    fn resolve_edge_endpoints(
        &self,
        graph_id: GraphId,
        table: &mut ResolvedLabelTable,
        removes_labels: bool,
    ) -> Result<(), RouterError> {
        let Some(definition) =
            crate::facade::stable::graph_type_catalog::parsed_graph_type_definition_for_graph_id(
                graph_id,
            )?
        else {
            return Ok(());
        };
        let schema = GraphTypePropertySchema::try_from_definition(&definition)
            .map_err(|err| RouterError::InvalidArgument(format!("graph type: {err}")))?;
        if removes_labels {
            for name in schema.edge_labels() {
                if table.edge.iter().any(|entry| entry.name == name)
                    || schema.edge_endpoint_types(&name).is_empty()
                {
                    continue;
                }
                let id = self.lookup_edge_label_id(graph_id, &name)?;
                let (profile, inline_schema) =
                    self.lookup_edge_inline_property_profile_and_inline_schema(graph_id, id);
                table.edge.push(ResolvedEdgeLabel::with_inline_schema(
                    name,
                    id,
                    profile,
                    inline_schema,
                ));
            }
        }
        for entry in &mut table.edge {
            let orientation = match schema.edge_is_undirected(&entry.name) {
                Some(true) => EndpointOrientation::Either,
                Some(false) | None => EndpointOrientation::Directed,
            };
            let mut endpoints = Vec::new();
            for (source, destination) in schema.edge_endpoint_types(&entry.name) {
                endpoints.push(ResolvedEdgeEndpoints {
                    source: self.vertex_label_ids(graph_id, &source)?,
                    destination: self.vertex_label_ids(graph_id, &destination)?,
                    orientation,
                });
            }
            entry.endpoints = endpoints;
        }
        Ok(())
    }

    /// The ids of the vertex labels `names`, which a graph type names and so has interned.
    fn vertex_label_ids(
        &self,
        graph_id: GraphId,
        names: &[String],
    ) -> Result<Vec<VertexLabelId>, RouterError> {
        names
            .iter()
            .map(|name| self.lookup_vertex_label_id(graph_id, name))
            .collect()
    }

    fn enrich_edge_labels_for_predicate_fusion(
        &self,
        graph_id: GraphId,
        table: &mut ResolvedLabelTable,
    ) -> Result<(), RouterError> {
        let fusion_ids = ROUTER_EDGE_INLINE_PROPERTY_PROFILES
            .with_borrow(|store| store.label_ids_with_nonzero_inline_property_bytes(graph_id));
        for id in fusion_ids {
            self.add_edge_label(graph_id, table, id)?;
        }
        Ok(())
    }

    /// Adds edge label `id` to `table`, with its inline property profile,
    /// unless the table already lists it.
    fn add_edge_label(
        &self,
        graph_id: GraphId,
        table: &mut ResolvedLabelTable,
        id: EdgeLabelId,
    ) -> Result<(), RouterError> {
        if table.edge.iter().any(|entry| entry.id == id) {
            return Ok(());
        }
        let name = self.reverse_edge_label_name(graph_id, id)?;
        let (profile, inline_schema) =
            self.lookup_edge_inline_property_profile_and_inline_schema(graph_id, id);
        table.edge.push(ResolvedEdgeLabel::with_inline_schema(
            name,
            id,
            profile,
            inline_schema,
        ));
        Ok(())
    }

    /// Adds every vertex and edge label of graph `graph_id` to `table`: a plan that hands over
    /// whole elements names their labels, and a shard keeps no names.
    fn add_every_label(
        &self,
        graph_id: GraphId,
        table: &mut ResolvedLabelTable,
    ) -> Result<(), RouterError> {
        ROUTER_VERTEX_LABEL_CATALOG.with_borrow(|catalog| {
            for id in catalog.iter_ids_for_graph(graph_id) {
                if table.vertex.iter().any(|entry| entry.id == id) {
                    continue;
                }
                if let Some(name) = catalog.get_name(graph_id, id) {
                    table.vertex.push(ResolvedVertexLabel { name, id });
                }
            }
        });
        let edge_ids: Vec<EdgeLabelId> = ROUTER_EDGE_LABEL_CATALOG
            .with_borrow(|catalog| catalog.iter_ids_for_graph(graph_id).collect());
        for id in edge_ids {
            self.add_edge_label(graph_id, table, id)?;
        }
        Ok(())
    }

    /// Resolves every property name `plans` use into ids for graph `graph_id`: properties a plan
    /// only reads must already exist, properties it may create are interned. A plan that hands
    /// over whole elements (`RETURN n`, `keys(n)`) gets every property of the graph, as a shard
    /// keeps no names.
    ///
    /// # Errors
    ///
    /// Returns [`RouterError::InvalidArgument`] when a property name is empty or too long,
    /// [`RouterError::NotFound`] when a read-only property is not interned, and
    /// [`RouterError::IdExhausted`] or [`RouterError::Conflict`] when interning fails.
    pub fn resolve_plan_properties(
        &self,
        graph_id: GraphId,
        plans: &[PhysicalPlan],
    ) -> Result<ResolvedPropertyTable, RouterError> {
        let mut out = ResolvedPropertyTable::default();
        let mut names = PropertyNameUse::Listed;
        for plan in plans {
            let uses = plan.property_uses();
            if uses.names == PropertyNameUse::Every {
                names = PropertyNameUse::Every;
            }
            for (name, intent) in uses.properties {
                validate_metadata_name(&name)?;
                let id = match intent {
                    PropertyUseIntent::ReadExisting => self.lookup_property_id(graph_id, &name)?,
                    PropertyUseIntent::CreateIfMissing => {
                        Self::commit_intern_property_name(graph_id, &name)?
                    }
                };
                if !out
                    .properties
                    .iter()
                    .any(|entry| entry.name == name.as_ref())
                {
                    out.properties.push(ResolvedProperty {
                        name: name.to_string(),
                        id,
                    });
                }
            }
        }
        if names == PropertyNameUse::Every {
            ROUTER_PROPERTY_CATALOG.with_borrow(|catalog| {
                for id in catalog.iter_ids_for_graph(graph_id) {
                    if out.properties.iter().any(|entry| entry.id == id) {
                        continue;
                    }
                    if let Some(name) = catalog.get_name(graph_id, id) {
                        out.properties.push(ResolvedProperty { name, id });
                    }
                }
            });
        }
        if plans.iter().any(PhysicalPlan::has_dml) {
            self.declare_numbers(graph_id, &mut out)?;
        }
        Ok(out)
    }

    /// Gives `table`, the properties of a write, the number types that the graph's type declares
    /// them with, label by label: the shard that writes knows which labels an element has
    /// (ADR 0174). A graph without a type declares none.
    ///
    /// # Errors
    ///
    /// The error of reading the graph's type, or of looking up a label it names.
    fn declare_numbers(
        &self,
        graph_id: GraphId,
        table: &mut ResolvedPropertyTable,
    ) -> Result<(), RouterError> {
        if table.properties.is_empty() {
            return Ok(());
        }
        let Some(definition) =
            crate::facade::stable::graph_type_catalog::parsed_graph_type_definition_for_graph_id(
                graph_id,
            )?
        else {
            return Ok(());
        };
        for element in &definition.elements {
            let (labels, properties) = match element {
                GraphTypeElement::Node(node) => (
                    schema_labels(node.label_set.as_ref(), node.name.as_ref()),
                    &node.properties,
                ),
                GraphTypeElement::Edge(edge) => (edge_schema_keys(edge), &edge.properties),
            };
            for declared in properties {
                let Some(number) = number_type(&declared.value_type) else {
                    continue;
                };
                let Some(property) = table
                    .properties
                    .iter()
                    .find(|entry| entry.name == declared.name)
                    .map(|entry| entry.id)
                else {
                    continue;
                };
                for name in &labels {
                    let label = match element {
                        GraphTypeElement::Node(_) => {
                            DeclaringLabel::Vertex(self.lookup_vertex_label_id(graph_id, name)?)
                        }
                        GraphTypeElement::Edge(_) => {
                            DeclaringLabel::Edge(self.lookup_edge_label_id(graph_id, name)?)
                        }
                    };
                    table.declared_numbers.push(DeclaredNumber {
                        property,
                        label,
                        number,
                    });
                }
            }
        }
        Ok(())
    }

    /// The vertex columns of the resolved `properties` of a write, from the graph's type: a shard
    /// declares them before it writes (ADR 0150). A graph without a type has none.
    ///
    /// # Errors
    ///
    /// A catalog error reading the graph's type, or [`vertex_column_types`]'s.
    pub(crate) fn resolve_vertex_columns(
        &self,
        graph_id: GraphId,
        properties: &ResolvedPropertyTable,
    ) -> Result<Vec<ResolvedVertexColumn>, RouterError> {
        let Some(definition) =
            crate::facade::stable::graph_type_catalog::parsed_graph_type_definition_for_graph_id(
                graph_id,
            )?
        else {
            return Ok(Vec::new());
        };
        let types = vertex_column_types(&definition)?;
        Ok(properties
            .properties
            .iter()
            .filter_map(|property| {
                types
                    .get(&property.name)
                    .map(|scalar| ResolvedVertexColumn {
                        property_id: property.id,
                        profile: scalar.edge_inline_property_profile(),
                    })
            })
            .collect())
    }
}
