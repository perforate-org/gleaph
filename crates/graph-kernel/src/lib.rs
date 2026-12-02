#![expect(
    clippy::as_conversions,
    clippy::cast_lossless,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::checked_conversions,
    clippy::doc_markdown,
    clippy::exhaustive_structs,
    clippy::expect_used,
    clippy::fn_params_excessive_bools,
    clippy::indexing_slicing,
    clippy::inline_always,
    clippy::match_same_arms,
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::must_use_candidate,
    clippy::needless_pass_by_value,
    clippy::return_self_not_must_use,
    clippy::struct_excessive_bools,
    elided_lifetimes_in_paths,
    missing_docs,
    unsafe_code,
    unused_qualifications,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]
#![cfg_attr(
    test,
    expect(
        clippy::too_many_lines,
        clippy::trivially_copy_pass_by_ref,
        clippy::unreadable_literal,
        clippy::wildcard_enum_match_arm,
        reason = "existing violations; remove each lint as the crate becomes clean of it"
    )
)]

#[cfg(feature = "canbench")]
mod bench;

pub mod bidirectional_catalog;
pub mod bytes;
pub mod canonical_export;
pub mod edge_inline_property_profile_store;
pub mod entry;
pub mod federation;
pub mod gql_dialect;
pub mod heap_cache;
pub mod index;
pub mod path;
pub mod plan_exec;
pub mod scoped_name_catalog;
pub mod seed_wire;
pub mod stable_layout;
pub mod stable_memory;
pub mod stable_record;
pub mod text_wire;
pub mod vector_index;

pub mod provisioning;

/// Instruction-budget constants owned by `gleaph-instruction-budget` (ADR 0060). Re-exported here
/// so existing callers migrate without a churn pass.
pub use gleaph_instruction_budget::{
    GRAPH_BATCH_FINAL_BOOKKEEPING_INSTRUCTION_HEADROOM,
    GRAPH_BATCH_INSTRUCTION_ESTIMATE_PER_OPERATION, MAX_DYNAMIC_UPDATE_INSTRUCTIONS,
    MAX_QUERY_CALL_INSTRUCTIONS, MAX_TIMER_MAINTENANCE_INSTRUCTIONS, MAX_UPDATE_CALL_INSTRUCTIONS,
    ROUTER_BATCH_CHUNK_WORK_INSTRUCTION_ESTIMATE, ROUTER_BATCH_WORK_INSTRUCTION_HEADROOM,
    TIMER_MAINTENANCE_INSTRUCTION_HEADROOM, UPDATE_CALL_INSTRUCTION_HEADROOM,
};

#[cfg(test)]
mod execution_limit_tests {
    use super::*;

    #[test]
    fn dynamic_update_budget_leaves_shared_headroom() {
        assert_eq!(
            MAX_DYNAMIC_UPDATE_INSTRUCTIONS + UPDATE_CALL_INSTRUCTION_HEADROOM,
            MAX_UPDATE_CALL_INSTRUCTIONS
        );
    }
}
