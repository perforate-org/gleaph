//! Per-invocation context for GQL execution (canister caller, runtime functions).

use std::fmt;

use candid::Principal;
use gleaph_gql_ic::principal_to_value;
use gleaph_graph_kernel::entry::{
    EdgeInlinePropertyProfile, EdgeLabelId, PropertyId, VertexLabelId,
};
use gleaph_graph_kernel::federation::ElementIdEncodingKey;
use gleaph_graph_kernel::gql_dialect::MSG_CALLER;
use gleaph_graph_kernel::name_index::{LabelIndex, PropertyIndex};
use gleaph_graph_kernel::plan_exec::{
    ConstrainedPropertyDispatch, EdgeOrderingPolicy, ResolvedEdgeLabel, ResolvedInlineSchema,
    ResolvedSearchWire, UniqueClaimDispatch,
};
use leaph_gql::Value;
use leaph_gql::ast::ObjectName;

/// Carries data that is fixed for one GQL execution (adhoc, prepared, or plan replay).
#[derive(Clone, Debug)]
pub struct GqlExecutionContext {
    // Default impl is provided below so write_journal defaults to true.
    /// Principal that called the Router (`ExecutePlanArgs::caller`), which `MSG_CALLER()` returns.
    /// Not the shard's own message caller, which is always the Router. `None` only for host runs
    /// without a Router dispatch, where `MSG_CALLER()` fails closed.
    pub caller: Option<Principal>,
    /// Router-resolved label names for this execution.
    pub resolved_labels: Option<LabelIndex>,
    /// Router-resolved property names for this execution.
    pub resolved_properties: Option<PropertyIndex>,
    /// The properties this write keeps in vertex columns: declared before anything is written
    /// (ADR 0150).
    pub vertex_columns: Vec<gleaph_graph_kernel::plan_exec::ResolvedVertexColumn>,
    /// Router-issued per-graph key for `ELEMENT_ID` and path element encoding.
    pub element_id_encoding_key: Option<[u8; 16]>,
    /// Cross-shard uniqueness claims the canonical segment must `Acquire` for the element it creates
    /// (ADR 0030). Empty for non-constrained operations.
    pub unique_claims: Vec<UniqueClaimDispatch>,
    /// Constrained `(vertex_label, property)` set the canonical segment consults to pin a `Release`
    /// for each freed value when it deletes/removes a constrained element (ADR 0030). Empty
    /// for operations that cannot release a constrained value.
    pub constrained_properties: Vec<ConstrainedPropertyDispatch>,
    /// `ShardLocalGlobal` fast-path claims (ADR 0030): the canonical segment preflights all
    /// of them against the local unique table and, only if all are clean, inserts them inside the
    /// same segment. Not reserved through the Router. Empty for non-`ShardLocalGlobal` operations.
    pub local_unique_claims: Vec<UniqueClaimDispatch>,
    /// Constrained `(vertex_label, property)` set for `ShardLocalGlobal` constraints (ADR 0030): a
    /// delete/remove of such an element frees its value directly in the local unique table
    /// (owner-matched) instead of pinning an outbox `Release`. Empty otherwise.
    pub local_constrained_properties: Vec<ConstrainedPropertyDispatch>,
    /// Router-resolved non-leading `SEARCH` relation (ADR 0034). When present, the single
    /// top-level `PlanOp::Search` joins input rows against this lookup. Kept as the raw wire so the
    /// executor builds the per-invocation hash lookup at query time.
    pub resolved_search: Option<ResolvedSearchWire>,
    /// When false, the canonical segment must not write the durable mutation journal entry.
    /// Used by `execute_plan_update_batch` when it manages one journal entry for a bulk group.
    pub write_journal: bool,
    /// Where a paged read (ADR 0158) starts its leading vertex scan; `None` runs the read whole.
    pub page: Option<PageStart>,
    /// In a seeded page of a leading `IndexUnion`, how many of its arms earlier index walks
    /// already read: a seed vertex one of them covers was read there, so the page skips it.
    pub union_arms_read: u32,
}

/// Where a paged read (ADR 0158) starts its leading vertex scan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageStart {
    /// The first page: from the scan's first vertex.
    First,
    /// Where the previous page ended.
    After(ScanPosition),
}

/// A position in a paged read's leading vertex scan: the vertex, and how many rows it had
/// produced (an expansion can produce several rows per vertex).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScanPosition {
    /// The scan's vertex.
    pub anchor: gleaph_graph_kernel::entry::VertexId,
    /// Rows that vertex had produced.
    pub rows: u32,
}

impl Default for GqlExecutionContext {
    fn default() -> Self {
        Self {
            caller: None,
            resolved_labels: None,
            resolved_properties: None,
            vertex_columns: Vec::new(),
            element_id_encoding_key: None,
            unique_claims: Vec::new(),
            constrained_properties: Vec::new(),
            local_unique_claims: Vec::new(),
            local_constrained_properties: Vec::new(),
            resolved_search: None,
            write_journal: true,
            page: None,
            union_arms_read: 0,
        }
    }
}

impl GqlExecutionContext {
    /// The Router-resolved entry of edge label `id`, if the Router sent one.
    #[must_use]
    pub fn resolved_edge_label(&self, id: EdgeLabelId) -> Option<&ResolvedEdgeLabel> {
        self.resolved_labels.as_ref()?.edge(id)
    }

    /// Vertex label id the Router resolved for `name`, or `None` when it resolved none.
    /// Without a resolved table, test and `canbench` builds fall back to the host test registry;
    /// production builds return `None`.
    #[must_use]
    pub fn resolved_vertex_label_id(&self, name: &str) -> Option<VertexLabelId> {
        if let Some(labels) = &self.resolved_labels {
            return labels.vertex_id(name);
        }
        #[cfg(any(test, feature = "canbench"))]
        {
            Some(crate::test_labels::vertex_label_id_for_name(name))
        }
        #[cfg(not(any(test, feature = "canbench")))]
        {
            None
        }
    }

    /// Edge label id the Router resolved for `name`, or `None` when it resolved none.
    /// Without a resolved table, test and `canbench` builds fall back to the host test registry;
    /// production builds return `None`.
    #[must_use]
    pub fn resolved_edge_label_id(&self, name: &str) -> Option<EdgeLabelId> {
        if let Some(labels) = &self.resolved_labels {
            return labels.edge_named(name).map(|label| label.id);
        }
        #[cfg(any(test, feature = "canbench"))]
        {
            Some(crate::test_labels::edge_label_id_for_name(name))
        }
        #[cfg(not(any(test, feature = "canbench")))]
        {
            None
        }
    }

    /// Name of the Router-resolved edge label `id`, or `None` when it resolved none.
    /// Without a resolved table, test and `canbench` builds fall back to the host test registry;
    /// production builds return `None`.
    #[must_use]
    pub fn resolved_edge_label_name(&self, id: EdgeLabelId) -> Option<String> {
        if let Some(labels) = &self.resolved_labels {
            return labels.edge(id).map(|label| label.name.clone());
        }
        #[cfg(any(test, feature = "canbench"))]
        {
            crate::test_labels::edge_label_name_for_id(id)
        }
        #[cfg(not(any(test, feature = "canbench")))]
        {
            None
        }
    }

    /// Router-projected ordering policy of edge label `name`; `None` when the label was not
    /// resolved (there is no test fallback).
    #[must_use]
    pub fn resolved_edge_label_ordering(&self, name: &str) -> Option<EdgeOrderingPolicy> {
        // No host-test fallback: the ordering policy is projected by the Router from the Graph
        // Type declaration (ADR 0052), so an unknown label must read as `None` (and fail
        // closed at the INSERTION(e) guard) rather than being invented from a test registry.
        self.resolved_labels
            .as_ref()
            .and_then(|labels| labels.edge_named(name))
            .map(|label| label.ordering)
    }

    /// Whether the Router supplied a label table, so names it lacks must fail closed.
    #[must_use]
    pub fn requires_resolved_labels(&self) -> bool {
        self.resolved_labels.is_some()
    }

    /// Inline property profile of edge label `id` from the resolved table (or the host test
    /// schema without one); a zero-width profile when the label stores no inline bytes.
    #[must_use]
    pub fn resolved_edge_inline_property_profile(
        &self,
        id: EdgeLabelId,
    ) -> EdgeInlinePropertyProfile {
        crate::edge_inline_property_schema::lookup_edge_inline_property_profile_with(
            self.resolved_labels.as_ref(),
            id,
        )
    }

    /// Router-resolved named inline property and matching inline property profile for an edge label.
    ///
    /// Returns `Some((property_id, inline_property_profile))` only when the Router projected a scalar inline
    /// schema for this concrete label. Struct inline schemas are excluded so that struct mutation
    /// attempts fail closed rather than falling through to scalar encoding / sidecar behavior.
    /// Graph must not infer this from the value or from any other source.
    #[must_use]
    pub fn resolved_edge_label_inline_property(
        &self,
        label_id: EdgeLabelId,
    ) -> Option<(PropertyId, EdgeInlinePropertyProfile)> {
        if let Some(labels) = &self.resolved_labels {
            let entry = labels.edge(label_id)?;
            let schema = entry.inline_schema()?;
            if !schema.is_scalar() {
                return None;
            }
            return Some((schema.property_id(), entry.inline_property_profile.clone()));
        }
        #[cfg(any(test, feature = "canbench"))]
        {
            let profile =
                crate::edge_inline_property_schema::lookup_edge_inline_property_profile(label_id);
            if profile.required_byte_width() == 0 {
                return None;
            }
            if crate::test_labels::edge_inline_struct_schema_for_id(label_id).is_some() {
                // Struct schemas are not exposed as scalar inline properties.
                return None;
            }
            let property_id = crate::test_labels::edge_inline_property_for_id(label_id)?;
            Some((property_id, profile))
        }
        #[cfg(not(any(test, feature = "canbench")))]
        {
            None
        }
    }

    /// Router-resolved inline schema for an edge label, including scalar and struct projections.
    ///
    /// Returns `None` when the label has no named inline slot. Callers that must fail closed on
    /// struct mutation attempts use this instead of `resolved_edge_label_inline_property`, which
    /// intentionally exposes only scalar projections.
    #[must_use]
    pub fn resolved_edge_label_inline_schema(
        &self,
        label_id: EdgeLabelId,
    ) -> Option<ResolvedInlineSchema> {
        if let Some(labels) = &self.resolved_labels {
            return labels
                .edge(label_id)
                .and_then(|entry| entry.inline_schema().cloned());
        }
        #[cfg(any(test, feature = "canbench"))]
        {
            crate::test_labels::edge_inline_struct_schema_for_id(label_id).or_else(|| {
                crate::test_labels::edge_inline_property_for_id(label_id)
                    .map(|property_id| ResolvedInlineSchema::Scalar { property_id })
            })
        }
        #[cfg(not(any(test, feature = "canbench")))]
        {
            None
        }
    }

    /// Property id the Router resolved for `name`, or `None` when it resolved none.
    /// Without a resolved table, test and `canbench` builds fall back to the host test registry;
    /// production builds return `None`.
    #[must_use]
    pub fn resolved_property_id(&self, name: &str) -> Option<PropertyId> {
        if let Some(properties) = &self.resolved_properties {
            return properties.id(name);
        }
        #[cfg(any(test, feature = "canbench"))]
        {
            Some(crate::test_labels::property_id_for_name(name))
        }
        #[cfg(not(any(test, feature = "canbench")))]
        {
            None
        }
    }

    /// How a shard names the labels and properties of the elements this execution hands over.
    #[must_use]
    pub fn element_names(&self) -> crate::plan::ElementNames<'_> {
        crate::plan::ElementNames::new(
            self.resolved_labels.as_ref(),
            self.resolved_properties.as_ref(),
        )
    }

    /// Whether the Router supplied a property table, so names it lacks must fail closed.
    #[must_use]
    pub fn requires_resolved_properties(&self) -> bool {
        self.resolved_properties.is_some()
    }

    /// The Router-issued element-id encoding key, or `None` when the execution carries none.
    pub fn element_id_encoding_key(&self) -> Option<ElementIdEncodingKey> {
        self.element_id_encoding_key.map(ElementIdEncodingKey)
    }
}

#[cfg(any(test, feature = "canbench"))]
impl GqlExecutionContext {
    /// Host graph tests without router registration (ADR 0019 `host_test_fixture` key).
    #[must_use]
    pub fn with_host_test_element_id_key() -> Self {
        Self {
            element_id_encoding_key: Some(ElementIdEncodingKey::host_test_fixture().0),
            ..Self::default()
        }
    }
}

/// Errors from supported runtime extension functions (e.g. `MSG_CALLER()`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuntimeFunctionError {
    /// `MSG_CALLER()` was evaluated without a canister caller (e.g. host tests).
    MissingCallerContext {
        /// Name of the function evaluated.
        function: &'static str,
    },
    /// The function was called with the wrong number of arguments.
    InvalidArity {
        /// Name of the function evaluated.
        function: &'static str,
        /// Number of arguments the function takes.
        expected: usize,
        /// Number of arguments supplied.
        got: usize,
    },
    /// The call used `DISTINCT`, which runtime functions do not accept.
    DistinctNotSupported {
        /// Name of the function evaluated.
        function: &'static str,
    },
    /// The function name was schema-qualified; runtime functions are unqualified only.
    QualifiedNameNotSupported {
        /// The qualified name as written, parts joined with `.`.
        name: String,
    },
}

impl fmt::Display for RuntimeFunctionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingCallerContext { function } => write!(
                f,
                "runtime function {function} requires a canister caller context"
            ),
            Self::InvalidArity {
                function,
                expected,
                got,
            } => write!(
                f,
                "runtime function {function} expects {expected} argument(s), got {got}"
            ),
            Self::DistinctNotSupported { function } => {
                write!(f, "runtime function {function} does not support DISTINCT")
            }
            Self::QualifiedNameNotSupported { name } => {
                write!(f, "runtime function name must be unqualified; got {name:?}")
            }
        }
    }
}

impl std::error::Error for RuntimeFunctionError {}

/// Evaluate a known runtime [`leaph_gql::ast::ExprKind::FunctionCall`].
///
/// Returns `Ok(None)` if the call is not a supported runtime function (caller should treat as
/// unsupported expression).
///
/// # Errors
///
/// For a recognized runtime function, returns
/// [`RuntimeFunctionError::QualifiedNameNotSupported`] for a qualified name,
/// [`RuntimeFunctionError::DistinctNotSupported`] when `distinct` is set,
/// [`RuntimeFunctionError::InvalidArity`] for the wrong argument count, and
/// [`RuntimeFunctionError::MissingCallerContext`] when `caller` is `None`.
pub fn try_eval_runtime_function_call(
    caller: Option<Principal>,
    name: &ObjectName,
    args: &[leaph_gql::ast::Expr],
    distinct: bool,
) -> Result<Option<Value>, RuntimeFunctionError> {
    let is_msg_caller = name
        .parts
        .last()
        .is_some_and(|p| MSG_CALLER.matches_ascii_case_insensitive(&[p.as_str()]));
    if !is_msg_caller {
        return Ok(None);
    }
    if name.parts.len() != 1 {
        return Err(RuntimeFunctionError::QualifiedNameNotSupported {
            name: name.parts.join("."),
        });
    }
    if distinct {
        return Err(RuntimeFunctionError::DistinctNotSupported {
            function: "MSG_CALLER",
        });
    }
    if !args.is_empty() {
        return Err(RuntimeFunctionError::InvalidArity {
            function: "MSG_CALLER",
            expected: 0,
            got: args.len(),
        });
    }
    let Some(p) = caller else {
        return Err(RuntimeFunctionError::MissingCallerContext {
            function: "MSG_CALLER",
        });
    };
    Ok(Some(principal_to_value(p)))
}
