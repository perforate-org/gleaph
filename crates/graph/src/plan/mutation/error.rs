use crate::facade::GraphStoreError;
use crate::gql_execution_context::RuntimeFunctionError;
use leaph_gql::types::EdgeDirection;
use std::fmt;

/// Why a plan mutation failed; raised before or during canonical writes.
#[derive(Debug)]
pub enum PlanMutationError {
    /// The graph store refused a read or write.
    Store(GraphStoreError),
    /// The plan carries an operator the mutation executor does not run; names the operator.
    UnsupportedOp(&'static str),
    /// An edge insert used a direction other than pointing right, pointing left or undirected.
    UnsupportedDirection(EdgeDirection),
    /// A variable that must name a vertex is unbound or bound to something else.
    MissingVertexBinding {
        /// The variable as written in the query.
        variable: String,
    },
    /// A variable that must name a vertex or edge is unbound or bound to something else.
    MissingElementBinding {
        /// The variable as written in the query.
        variable: String,
    },
    /// The expression assigned to a property is not one the evaluator supports.
    UnsupportedExpression {
        /// Property the expression was assigned to.
        property: String,
    },
    /// Operand type or shape is invalid for the expression (e.g. `NOT` on a string).
    InvalidExpressionValue {
        /// Property the expression was assigned to.
        property: String,
    },
    /// The assigned expression divided by zero.
    ExpressionDivisionByZero {
        /// Property the expression was assigned to.
        property: String,
    },
    /// The assigned expression overflowed its numeric type.
    ExpressionNumericOverflow {
        /// Property the expression was assigned to.
        property: String,
    },
    /// The assigned expression exceeded the precision of its exact numeric type.
    ExpressionNumericPrecisionOverflow {
        /// Property the expression was assigned to.
        property: String,
    },
    /// The assigned expression produced a NaN or infinite float.
    ExpressionNonFiniteNumeric {
        /// Property the expression was assigned to.
        property: String,
    },
    /// The assigned expression compared values of incomparable types.
    ExpressionIncomparableValues {
        /// Property the expression was assigned to.
        property: String,
    },
    /// The assigned expression needed a numeric conversion the evaluator does not support.
    ExpressionUnsupportedNumericConversion {
        /// Property the expression was assigned to.
        property: String,
    },
    /// `SET x = ...` was given a value that is not a record.
    InvalidPropertyReplacement {
        /// The variable whose properties were being replaced.
        variable: String,
    },
    /// A `SET` item kind the executor does not support; names the item kind.
    UnsupportedSetItem(&'static str),
    /// A `REMOVE` item kind the executor does not support; names the item kind.
    UnsupportedRemoveItem(&'static str),
    /// Required inline scalar property was missing on an edge insert/replacement.
    MissingRequiredInlineProperty {
        /// Edge label name.
        label: String,
        /// The required inline property.
        property: String,
    },
    /// The same inline property was assigned more than once.
    DuplicateInlinePropertyAssignment {
        /// The repeated inline property.
        property: String,
    },
    /// Inline scalar properties cannot be set to `NULL` until an absence representation exists.
    NullInlineProperty {
        /// The inline property assigned `NULL`.
        property: String,
    },
    /// The assigned value is not representable in the inline scalar encoding.
    InvalidInlinePropertyValue {
        /// The inline property.
        property: String,
        /// Why the value does not encode.
        reason: String,
    },
    /// `REMOVE e.inline_property` is rejected until an absence representation exists.
    CannotRemoveInlineProperty {
        /// The inline property named by `REMOVE`.
        property: String,
    },
    /// Fixed-size inline STRUCT mutation packing is not implemented in this slice.
    UnsupportedInlineStructMutation {
        /// Edge label name.
        label: String,
        /// The inline struct property.
        property: String,
    },

    /// A sidecar property value cannot be persisted as binary bytes (e.g. extension without a
    /// binary payload). Rejected before any canonical write so a partially initialized edge or a
    /// torn all-properties replacement cannot occur.
    InvalidSidecarPropertyValue {
        /// The sidecar property.
        property: String,
        /// Why the value cannot be persisted.
        reason: String,
    },
    /// The plan references a `$name` parameter the request did not supply.
    MissingParameter {
        /// Parameter name without the `$`.
        name: String,
    },
    /// The Router supplied a label table that lacks a label the plan names.
    MissingResolvedLabel {
        /// `"node"` or `"edge"`.
        namespace: &'static str,
        /// The unresolved label name.
        name: String,
    },
    /// The Router supplied a property table that lacks a property the plan names.
    MissingResolvedProperty {
        /// The unresolved property name.
        name: String,
    },
    /// A runtime function such as `MSG_CALLER()` failed.
    RuntimeFunction(RuntimeFunctionError),
    /// `CALL` named a `GLEAPH.*` procedure that does not exist.
    UnknownGleaphProcedure {
        /// The procedure name as written.
        name: String,
    },
    /// A finalize procedure was called with arguments of the wrong shape.
    InvalidFinalizeProcedureArgs {
        /// The procedure called.
        procedure: &'static str,
        /// Description of the arguments it takes.
        expected: &'static str,
    },
    /// A `GLEAPH.VERTEX_LIST` argument was not a bound vertex variable.
    InvalidFinalizeVertexListArg,
    /// A `CALL ... YIELD` variable is missing from the procedure's output.
    MissingProcedureYield {
        /// The yielded variable.
        variable: String,
    },
    /// A `FILTER` between data-modifying statements failed to evaluate on a row.
    Filter(Box<crate::plan::query::PlanQueryError>),
    /// A `MERGE` pattern failed to match against a row.
    Merge(Box<crate::plan::query::PlanQueryError>),
    /// The write would leave an edge with this label between vertices whose labels its graph
    /// type does not let it connect.
    EdgeEndpointLabels {
        /// The edge label.
        edge_label: String,
    },
    /// A value written to `property` that reads the row failed to evaluate.
    RowValue {
        /// The property the value is written to.
        property: String,
        /// Why it failed.
        error: Box<crate::plan::query::PlanQueryError>,
    },
}

impl fmt::Display for PlanMutationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(err) => write!(f, "{err}"),
            Self::UnsupportedOp(op) => write!(f, "unsupported plan mutation operator: {op}"),
            Self::UnsupportedDirection(direction) => {
                write!(f, "unsupported insert edge direction: {direction:?}")
            }
            Self::MissingVertexBinding { variable } => {
                write!(f, "missing vertex binding for '{variable}'")
            }
            Self::MissingElementBinding { variable } => {
                write!(f, "missing graph element binding for '{variable}'")
            }
            Self::UnsupportedExpression { property } => {
                write!(f, "unsupported property expression for '{property}'")
            }
            Self::InvalidExpressionValue { property } => {
                write!(f, "invalid property expression value for '{property}'")
            }
            Self::ExpressionDivisionByZero { property } => write!(
                f,
                "division by zero in property expression for '{property}'"
            ),
            Self::ExpressionNumericOverflow { property } => write!(
                f,
                "numeric overflow in property expression for '{property}'"
            ),
            Self::ExpressionNumericPrecisionOverflow { property } => write!(
                f,
                "numeric precision overflow in property expression for '{property}'"
            ),
            Self::ExpressionNonFiniteNumeric { property } => write!(
                f,
                "non-finite float result in property expression for '{property}'"
            ),
            Self::ExpressionIncomparableValues { property } => write!(
                f,
                "incomparable values in property expression comparison for '{property}'"
            ),
            Self::ExpressionUnsupportedNumericConversion { property } => write!(
                f,
                "unsupported numeric conversion in property expression for '{property}'"
            ),
            Self::InvalidPropertyReplacement { variable } => {
                write!(f, "SET {variable} = ... requires a record value")
            }
            Self::UnsupportedSetItem(item) => write!(f, "unsupported SET item: {item}"),
            Self::UnsupportedRemoveItem(item) => write!(f, "unsupported REMOVE item: {item}"),
            Self::MissingRequiredInlineProperty { label, property } => write!(
                f,
                "edge label {label} requires inline property '{property}'"
            ),
            Self::DuplicateInlinePropertyAssignment { property } => {
                write!(f, "inline property '{property}' assigned more than once")
            }
            Self::NullInlineProperty { property } => {
                write!(f, "inline property '{property}' cannot be NULL")
            }
            Self::InvalidInlinePropertyValue { property, reason } => write!(
                f,
                "invalid value for inline property '{property}': {reason}"
            ),
            Self::CannotRemoveInlineProperty { property } => {
                write!(f, "inline property '{property}' cannot be removed")
            }
            Self::UnsupportedInlineStructMutation { label, property } => {
                write!(
                    f,
                    "inline struct property '{property}' on label '{label}' cannot be mutated in this slice"
                )
            }
            Self::InvalidSidecarPropertyValue { property, reason } => {
                write!(
                    f,
                    "invalid sidecar property value for '{property}': {reason}"
                )
            }
            Self::MissingParameter { name } => write!(f, "missing parameter '{name}'"),
            Self::MissingResolvedLabel { namespace, name } => {
                write!(f, "missing router-resolved {namespace} label '{name}'")
            }
            Self::MissingResolvedProperty { name } => {
                write!(f, "missing router-resolved property '{name}'")
            }
            Self::RuntimeFunction(err) => write!(f, "{err}"),
            Self::UnknownGleaphProcedure { name } => {
                write!(f, "unknown Gleaph procedure: {name}")
            }
            Self::InvalidFinalizeProcedureArgs {
                procedure,
                expected,
            } => {
                write!(f, "{procedure} expects {expected}")
            }
            Self::InvalidFinalizeVertexListArg => {
                write!(f, "GLEAPH.VERTEX_LIST expects bound node variables")
            }
            Self::MissingProcedureYield { variable } => {
                write!(f, "missing CALL YIELD binding '{variable}'")
            }
            Self::Filter(err) => write!(f, "FILTER: {err}"),
            Self::Merge(err) => write!(f, "MERGE: {err}"),
            Self::RowValue { property, error } => write!(f, "value of '{property}': {error}"),
            Self::EdgeEndpointLabels { edge_label } => write!(
                f,
                "the graph type does not let an edge labelled '{edge_label}' connect these vertices"
            ),
        }
    }
}

impl std::error::Error for PlanMutationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(err) => Some(err),
            Self::Filter(err) | Self::Merge(err) | Self::RowValue { error: err, .. } => {
                Some(err.as_ref())
            }
            _ => None,
        }
    }
}

impl From<RuntimeFunctionError> for PlanMutationError {
    fn from(value: RuntimeFunctionError) -> Self {
        Self::RuntimeFunction(value)
    }
}

impl From<GraphStoreError> for PlanMutationError {
    fn from(value: GraphStoreError) -> Self {
        Self::Store(value)
    }
}
