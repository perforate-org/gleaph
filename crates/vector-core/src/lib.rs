//! The async-free core of the Gleaph vector canister.
//!
//! Everything here is plain Rust that Verus checks: `cargo verus verify -p gleaph-vector-core`
//! with the pinned stack (`scripts/verus-0.2026.10.18`). The canister crate owns Candid, timers,
//! and inter-canister calls; it calls into this crate for every state change.
#![expect(
    clippy::allow_attributes,
    clippy::allow_attributes_without_reason,
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::exhaustive_structs,
    clippy::fn_params_excessive_bools,
    clippy::indexing_slicing,
    clippy::manual_let_else,
    clippy::many_single_char_names,
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::must_use_candidate,
    clippy::needless_for_each,
    clippy::partial_pub_fields,
    clippy::struct_excessive_bools,
    clippy::too_many_lines,
    clippy::trivially_copy_pass_by_ref,
    clippy::unwrap_used,
    clippy::wildcard_enum_match_arm,
    missing_docs,
    unused_qualifications,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]
#![cfg_attr(
    test,
    expect(
        clippy::unreadable_literal,
        reason = "existing violations; remove each lint as the crate becomes clean of it"
    )
)]
#![allow(unused_imports)]

pub mod ann;
pub mod blocks;
pub mod bucket;
pub mod clock;
pub mod codec;
pub mod index;
pub mod mem;
pub mod partition;
pub mod rows;
pub mod stable;
pub mod subject_bucket;
pub mod subject_table;
pub mod table_spec;
