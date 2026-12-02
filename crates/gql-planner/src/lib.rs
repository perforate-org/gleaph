//! GQL query planner for the Gleaph graph database.
//!
//! This crate converts parsed GQL ASTs (from `gleaph-gql`) into physical
//! execution plans. It performs cost-based anchor selection, filter/limit
//! pushdown, and produces human-readable explain output.
//!
//! # Usage
//!
//! ```rust,no_run
//! use gleaph_gql::parser;
//! use gleaph_gql_planner::{build_plan, explain_plan};
//!
//! let program = parser::parse("MATCH (n:User) RETURN n.name").unwrap();
//! // Extract the query from the program...
//! ```
//!
//! The executor (which actually runs plans against a graph) lives in a
//! separate crate.

#![expect(
    clippy::allow_attributes,
    clippy::allow_attributes_without_reason,
    clippy::as_conversions,
    clippy::assigning_clones,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::doc_markdown,
    clippy::exhaustive_structs,
    clippy::expect_used,
    clippy::fn_params_excessive_bools,
    clippy::format_collect,
    clippy::format_push_string,
    clippy::inconsistent_struct_constructor,
    clippy::indexing_slicing,
    clippy::items_after_statements,
    clippy::manual_let_else,
    clippy::match_same_arms,
    clippy::match_wildcard_for_single_variants,
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::must_use_candidate,
    clippy::needless_pass_by_value,
    clippy::ref_option,
    clippy::return_self_not_must_use,
    clippy::struct_excessive_bools,
    clippy::struct_field_names,
    clippy::too_many_lines,
    clippy::trivially_copy_pass_by_ref,
    clippy::unnecessary_wraps,
    clippy::unwrap_used,
    clippy::wildcard_enum_match_arm,
    missing_docs,
    unreachable_pub,
    unused_qualifications,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]
#![cfg_attr(
    not(test),
    expect(
        clippy::wildcard_imports,
        reason = "existing violations; remove each lint as the crate becomes clean of it"
    )
)]

pub mod anchor;
pub mod binding_layout;
pub mod cost;
pub mod cse;
pub mod explain;
mod expr_alias;
pub mod expr_children;
pub mod join_order;
pub mod ordered_delivery;
pub mod output_schema;
pub mod path_extensions;
pub mod plan;
pub mod planner;
pub mod property_projection;
pub mod pushdown;
pub mod semantic;
pub mod stats;
pub mod text_scan;

#[cfg(feature = "plan-wire")]
pub mod wire;

mod variable_refs;

// Re-export key types and functions.
pub use binding_layout::{BindingLayout, SharedBindingLayout, derive_binding_layout};
pub use explain::explain_plan;
pub use expr_children::for_each_immediate_child_expr;
pub use output_schema::{OutputBindingKind, OutputColumn, OutputSchema, derive_output_schema};
pub use path_extensions::{
    PathPatternExtensionContext, PathPatternExtensionHandler, PlanBuildOptions,
    RejectingPathExtensionHandler, SingleEdgePathInfo,
};
pub use plan::{
    EdgeLabelRef, LabelUseIntent, NodeLabelRef, PhysicalPlan, PlanAnnotations, PlanDiagnostics,
    PlanLabelUses, PlanOp, PlanPropertyUses, PlanSummary, PropertyUseIntent, ShortestPathCost,
    UseGraphPushdownInfo, plan_contains_search,
};
pub use planner::{
    PlanBuildOutput, PlannerError, analyze_remote_use_graph_pushdown, build_block_plan,
    build_block_plan_output, build_block_plan_output_for_execute,
    build_block_plan_output_for_execute_with_schema, build_block_plan_output_with_schema,
    build_block_plan_with_schema, build_block_plan_with_schema_and_options, build_composite_plan,
    build_composite_plan_output, build_composite_plan_output_with_schema,
    build_composite_plan_with_schema, build_plan, build_plan_output, build_plan_output_for_execute,
    build_plan_output_for_execute_with_schema, build_plan_output_with_schema,
    build_plan_with_schema, build_plan_with_schema_and_options, build_statement_plan,
    build_statement_plan_output, build_statement_plan_output_with_schema,
    build_statement_plan_with_options, build_statement_plan_with_schema,
};
pub use pushdown::collect_variables as collect_expr_variables;
pub use stats::{GraphStats, NoStats, TableStats};
