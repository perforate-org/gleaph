mod aggregate;
mod arena;
mod edge_inline_property_batch_kernel;
mod edge_vector_kernel;
mod error;
mod executor;
mod live_vars;
mod materialize;
mod row;
mod sort_keys;

#[cfg(test)]
pub(crate) use executor::test_support::{MockPropertyIndex, configure_test_index};

pub use error::PlanQueryError;
pub use executor::EdgeBinding;
pub use executor::PlanQueryExecutor;
pub(crate) use executor::execute_plan_query_bindings_with_outcome;
pub(crate) use executor::param_map_key;
pub(crate) use executor::validate_and_decode_inline_struct;
pub(crate) use executor::{
    Destination, DestinationScan, Trail, WalkCarry, WalkExit, destination_scan, exits_to_wire,
    meets_other_shards, rows_from_wire, writing_exits,
};
pub use executor::{
    ElementNames, PathBinding, PlanBinding, PlanQueryResult, execute_plan_query,
    execute_plan_query_bindings, execute_plan_query_bindings_with_initial_rows,
    materialize_plan_rows, materialize_plan_rows_for_schema,
};
pub(crate) use executor::{MutationRow, MutationRowReader};
pub use materialize::{PlanQueryBindings, hydrate_plan_rows};
pub use row::{PlanQueryRow, PlanRow, empty_row_for_plan};
