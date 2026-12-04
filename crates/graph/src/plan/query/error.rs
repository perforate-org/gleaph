use crate::facade::GraphStoreError;
use crate::gql_execution_context::RuntimeFunctionError;
use crate::plan::expr_evaluator::ExprEvaluationError;
use gleaph_gql::types::EdgeDirection;
use std::fmt;

/// Why a plan query (read) failed.
#[derive(Debug)]
pub enum PlanQueryError {
    /// The graph store refused a read.
    Store(GraphStoreError),
    /// Inter-canister call to `gleaph-graph-index` failed (includes `detail` for operators).
    FederatedIndexCall {
        /// The index operation that failed.
        op: &'static str,
        /// Transport or index error text.
        detail: String,
    },
    /// A pending-posting flush failed mid-batch, but the whole batch was durably journaled
    /// for repair and the maintenance timer was armed (ADR 0023). The store mutation and
    /// label-stats deltas are already durable; the index converges asynchronously. The
    /// idempotency-journal path finalizes the mutation instead of leaving it `Incomplete`;
    /// other callers treat it as a recoverable error.
    IndexFlushDeferred {
        /// The flush operation that failed.
        op: &'static str,
        /// Transport or index error text.
        detail: String,
    },
    /// The plan carries an operator the query executor does not run; names the operator.
    UnsupportedOp(&'static str),
    /// An expand used an edge direction the executor does not support.
    UnsupportedDirection(EdgeDirection),
    /// An expression kind the query evaluator does not handle.
    UnsupportedExpression {
        /// Free-form detail: the expression kind (its `Debug` form) or a short reason.
        expression: String,
    },
    /// A variable the operator reads is not bound in the row.
    MissingBinding {
        /// The variable as written in the query.
        variable: String,
    },
    /// A clause that introduces a variable (LET, FOR, a SEARCH alias, a projection column) met a
    /// row that already binds that name. Validation rejects such plans, so this is a plan defect.
    VariableAlreadyBound {
        /// The variable introduced twice.
        variable: String,
    },
    /// The plan references a `$name` parameter the request did not supply.
    MissingParameter {
        /// Parameter name without the `$`.
        name: String,
    },
    /// The Router supplied a label table that lacks a label the plan names.
    MissingResolvedLabel {
        /// `"edge"` for an edge label; `"node"` for a vertex label, except label-expression
        /// evaluation (`IS LABELED`), which says `"vertex"`.
        namespace: &'static str,
        /// The unresolved label name.
        name: String,
    },
    /// The Router supplied a property table that lacks a property the plan names.
    MissingResolvedProperty {
        /// The unresolved property name.
        name: String,
    },
    /// The query needs element ids but the execution carries no Router-issued encoding key.
    MissingElementIdEncodingKey,
    /// Operand type or shape is invalid for the expression.
    InvalidExpressionValue {
        /// Free-form detail naming the bad operand, or `"query"` when converted from an
        /// [`ExprEvaluationError`], which carries no context.
        expression: String,
    },
    /// An expression divided by zero.
    ExpressionDivisionByZero {
        /// Always `"query"`: only the [`ExprEvaluationError`] conversion produces this variant.
        expression: String,
    },
    /// An expression overflowed its numeric type.
    ExpressionNumericOverflow {
        /// The overflowing aggregate (`"COUNT(DISTINCT)"`, `"AVG(DISTINCT)"`), or `"query"` when
        /// converted from an [`ExprEvaluationError`], which carries no context.
        expression: String,
    },
    /// An expression exceeded the precision of its exact numeric type.
    ExpressionNumericPrecisionOverflow {
        /// Always `"query"`: only the [`ExprEvaluationError`] conversion produces this variant.
        expression: String,
    },
    /// An expression produced a NaN or infinite float.
    ExpressionNonFiniteNumeric {
        /// Always `"query"`: only the [`ExprEvaluationError`] conversion produces this variant.
        expression: String,
    },
    /// An expression compared values of incomparable types.
    ExpressionIncomparableValues {
        /// Always `"query"`: only the [`ExprEvaluationError`] conversion produces this variant.
        expression: String,
    },
    /// An expression needed a numeric conversion the evaluator does not support.
    ExpressionUnsupportedNumericConversion {
        /// Always `"query"`: only the [`ExprEvaluationError`] conversion produces this variant.
        expression: String,
    },
    /// A `LIMIT` or `OFFSET` value is not a non-negative integer that fits `usize`.
    InvalidLimit {
        /// The value supplied.
        value: gleaph_gql::Value,
    },
    /// `ORDER BY` met two keys of incomparable types.
    IncomparableSortValues {
        /// One of the two keys.
        left: gleaph_gql::Value,
        /// The other key.
        right: gleaph_gql::Value,
    },
    /// A runtime function such as `MSG_CALLER()` failed.
    RuntimeFunction(RuntimeFunctionError),
    /// `GLEAPH.COST` shortest-path edge cost evaluation failed (message is user-facing).
    GleaphCost {
        /// User-facing error text.
        message: String,
    },
    /// `ORDER BY INSERTION(e)` order preparation failed (message is user-facing).
    InsertionOrder {
        /// User-facing error text.
        message: String,
    },
}

impl fmt::Display for PlanQueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(err) => write!(f, "{err}"),
            Self::FederatedIndexCall { op, detail } => {
                write!(f, "federated index {op} failed: {detail}")
            }
            Self::IndexFlushDeferred { op, detail } => {
                write!(f, "index flush deferred for repair ({op}): {detail}")
            }
            Self::UnsupportedOp(op) => write!(f, "unsupported plan query operator: {op}"),
            Self::UnsupportedDirection(direction) => {
                write!(f, "unsupported query edge direction: {direction:?}")
            }
            Self::UnsupportedExpression { expression } => {
                write!(f, "unsupported query expression: {expression}")
            }
            Self::MissingBinding { variable } => write!(f, "missing binding for '{variable}'"),
            Self::VariableAlreadyBound { variable } => {
                write!(f, "variable '{variable}' is already bound")
            }
            Self::MissingParameter { name } => write!(f, "missing parameter '{name}'"),
            Self::MissingResolvedLabel { namespace, name } => {
                write!(f, "missing router-resolved {namespace} label '{name}'")
            }
            Self::MissingResolvedProperty { name } => {
                write!(f, "missing router-resolved property '{name}'")
            }
            Self::MissingElementIdEncodingKey => {
                write!(
                    f,
                    "missing router-issued element id encoding key for this graph"
                )
            }
            Self::InvalidExpressionValue { expression } => {
                write!(f, "invalid query expression value for '{expression}'")
            }
            Self::ExpressionDivisionByZero { expression } => {
                write!(f, "division by zero in query expression for '{expression}'")
            }
            Self::ExpressionNumericOverflow { expression } => {
                write!(f, "numeric overflow in query expression for '{expression}'")
            }
            Self::ExpressionNumericPrecisionOverflow { expression } => {
                write!(
                    f,
                    "numeric precision overflow in query expression for '{expression}'"
                )
            }
            Self::ExpressionNonFiniteNumeric { expression } => {
                write!(
                    f,
                    "non-finite float result in query expression for '{expression}'"
                )
            }
            Self::ExpressionIncomparableValues { expression } => {
                write!(
                    f,
                    "incomparable values in query expression for '{expression}'"
                )
            }
            Self::ExpressionUnsupportedNumericConversion { expression } => {
                write!(
                    f,
                    "unsupported numeric conversion in query expression for '{expression}'"
                )
            }
            Self::InvalidLimit { value } => write!(f, "invalid LIMIT/OFFSET value: {value:?}"),
            Self::IncomparableSortValues { left, right } => {
                write!(f, "incomparable ORDER BY values: {left:?} and {right:?}")
            }
            Self::RuntimeFunction(err) => write!(f, "{err}"),
            Self::GleaphCost { message } => write!(f, "{message}"),
            Self::InsertionOrder { message } => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for PlanQueryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(err) => Some(err),
            _ => None,
        }
    }
}

impl From<GraphStoreError> for PlanQueryError {
    fn from(value: GraphStoreError) -> Self {
        Self::Store(value)
    }
}

impl From<RuntimeFunctionError> for PlanQueryError {
    fn from(value: RuntimeFunctionError) -> Self {
        Self::RuntimeFunction(value)
    }
}

impl From<ExprEvaluationError> for PlanQueryError {
    fn from(value: ExprEvaluationError) -> Self {
        match value {
            ExprEvaluationError::InvalidValue => Self::InvalidExpressionValue {
                expression: "query".to_owned(),
            },
            ExprEvaluationError::DivisionByZero => Self::ExpressionDivisionByZero {
                expression: "query".to_owned(),
            },
            ExprEvaluationError::NumericOverflow => Self::ExpressionNumericOverflow {
                expression: "query".to_owned(),
            },
            ExprEvaluationError::NumericPrecisionOverflow => {
                Self::ExpressionNumericPrecisionOverflow {
                    expression: "query".to_owned(),
                }
            }
            ExprEvaluationError::NonFiniteNumeric => Self::ExpressionNonFiniteNumeric {
                expression: "query".to_owned(),
            },
            ExprEvaluationError::IncomparableValues => Self::ExpressionIncomparableValues {
                expression: "query".to_owned(),
            },
            ExprEvaluationError::UnsupportedNumericConversion => {
                Self::ExpressionUnsupportedNumericConversion {
                    expression: "query".to_owned(),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::expr_evaluator::ExprEvaluationError;

    #[test]
    fn expr_precision_overflow_maps_to_plan_query_error() {
        let err: PlanQueryError = ExprEvaluationError::NumericPrecisionOverflow.into();
        assert!(matches!(
            err,
            PlanQueryError::ExpressionNumericPrecisionOverflow { .. }
        ));
    }

    #[test]
    fn expr_numeric_overflow_maps_to_plan_query_error() {
        let err: PlanQueryError = ExprEvaluationError::NumericOverflow.into();
        assert!(matches!(
            err,
            PlanQueryError::ExpressionNumericOverflow { .. }
        ));
    }
}
