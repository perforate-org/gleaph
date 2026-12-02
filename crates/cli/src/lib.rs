//! The Gleaph command-line interface library.
//!
//! The subcommand modules live here so integration tests (and the PocketIC E2E suite) can drive
//! the exact transports and pure helpers the `gleaph` binary uses; [`main.rs`](../main.rs) owns
//! only argument parsing and dispatch.

#![expect(
    clippy::allow_attributes,
    clippy::allow_attributes_without_reason,
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::doc_link_with_quotes,
    clippy::doc_markdown,
    clippy::exhaustive_structs,
    clippy::expect_used,
    clippy::float_cmp,
    clippy::fn_params_excessive_bools,
    clippy::format_collect,
    clippy::format_push_string,
    clippy::indexing_slicing,
    clippy::items_after_statements,
    clippy::manual_let_else,
    clippy::match_same_arms,
    clippy::match_wildcard_for_single_variants,
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::must_use_candidate,
    clippy::needless_continue,
    clippy::needless_for_each,
    clippy::needless_pass_by_value,
    clippy::partial_pub_fields,
    clippy::struct_excessive_bools,
    clippy::too_many_lines,
    clippy::unnecessary_debug_formatting,
    clippy::unnecessary_wraps,
    clippy::unwrap_used,
    clippy::wildcard_enum_match_arm,
    missing_docs,
    unsafe_code,
    unused_qualifications,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]
#![cfg_attr(
    test,
    expect(
        clippy::used_underscore_binding,
        reason = "existing violations; remove each lint as the crate becomes clean of it"
    )
)]

pub mod ask;
pub mod ask_config;
pub mod auth;
pub mod config;
pub mod decision;
pub mod embed;
pub mod embedding;
pub mod gql;
pub mod grants;
pub mod identity;
pub mod load;
pub mod migration;
pub mod network;
pub mod prepared;
pub mod progress;
pub mod remote;
pub mod routing_log;
pub mod slots;
pub mod text_index;
pub mod vector;
