//! Physical plan mutation execution against [`crate::facade::GraphStore`].

#[cfg(feature = "cypher")]
mod cypher_function;
mod expr_evaluator;
mod ic_wire;
/// Mutation operators (`INSERT`, `SET`, `REMOVE`, `DELETE`, procedure calls) and their errors.
pub mod mutation;
/// Read operators, binding rows and their materialization into result values.
pub mod query;
pub(crate) mod seed_anchor;
pub(crate) mod time;

pub use ic_wire::{
    GqlWireDecodeError, GqlWireRow, GqlWireRows, ic_wire_from_plan_query_result,
    plan_query_result_from_ic_wire,
};
pub use mutation::{
    MutationPropertyExprEvaluation, MutationPropertyExprEvaluator, PendingUniqueRelease,
    PlanMutationBindings, PlanMutationError, PlanMutationExecutor, SeededMutationRow,
    execute_mutation_tail_async, execute_ops, plan_contains_gleaph_finalize_call, read_prefix_len,
};
pub use query::PlanQueryExecutor;
pub(crate) use query::execute_plan_query_bindings_with_outcome;
pub use query::{
    EdgeBinding, ElementNames, PathBinding, PlanBinding, PlanQueryBindings, PlanQueryError,
    PlanQueryResult, PlanQueryRow, empty_row_for_plan, execute_plan_query,
    execute_plan_query_bindings, execute_plan_query_bindings_with_initial_rows, hydrate_plan_rows,
    materialize_plan_rows, materialize_plan_rows_for_schema,
};
