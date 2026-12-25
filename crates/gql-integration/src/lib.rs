//! Gleaph-specific integration between generic GQL parsing/planning and Graph/Router execution.
//!
//! This crate sits between portable GQL planning and Gleaph execution. It intentionally does not own
//! storage, canister calls, or generic GQL syntax. Its public modules are narrowly scoped:
//!
//! - `path_extension::GLEAPH_PATH_EXTENSION_HANDLER` translates Gleaph path-extension clauses
//!   (e.g. `GLEAPH COST`) into planner concepts consumed by Router and Graph planning.
//!
//! `leaph_gql` and `leaph_gql_planner` remain portable and gain no Router/Graph/ICP concepts.

#![expect(
    clippy::exhaustive_structs,
    clippy::indexing_slicing,
    clippy::wildcard_enum_match_arm,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]

pub mod column_name;
pub mod number_type;
pub mod path_extension;
pub mod write_walk;
