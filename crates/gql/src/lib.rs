//! GQL parser crate -- ISO/IEC 39075 (GQL) compliant graph query language parser.
//!
//! This crate provides:
//! - A [`Value`] type covering all GQL standard scalar and constructed types,
//!   with an [`ExtensionValue`](value::ExtensionValue) trait for platform-specific extensions.
//! - An ISO-8601 temporal parser/formatter ([`temporal`]).
//! - Core types ([`types`]) including [`LabelExpr`], [`Int256`], [`Uint256`], [`Decimal`].
//! - Value comparison ([`value::cmp::compare_values`]) supporting cross-width integers.
//! - [`ExtensionValue::hash_join_key`](value::ExtensionValue::hash_join_key) for join-bucket / DISTINCT-style hashing (not `std::hash::Hash` on [`Value`]).
//!
//! # Feature flags
//!
//! - `cypher` -- Enables Cypher-compatible syntax extensions (e.g. relationship patterns, property access).
//! - `sql-compat` -- Enables SQL-compatible syntax extensions (e.g. SQL-style expressions and operators).
//! - `gleaph` -- Enables Gleaph-specific GQL syntax extensions such as `SEARCH ... IN (VECTOR INDEX ...)`
//!   edge `INLINE` schema modifiers, and `///` doc comments retained on the AST.
//!   This feature is **non-default**; standard-GQL consumers should not enable it.
//! - `format` -- Enables the AST-based query formatter (`crate::format`). Does not imply `gleaph`;
//!   select both features to format Gleaph-specific syntax.
//! - `i256` / `u256` / `f16` / `decimal` -- Enable the matching `Value` variants and numeric
//!   operations (default). Turn them off to drop `ethnum` / `half` / `rust_decimal` from the
//!   build (e.g. a format-only WASM bundle).
//! - `f128` -- Enables `Value::Float128` using `std::f128` (requires nightly).
//! - `f256` -- Enables `Value::Float256` using the `f256` crate (large; opt-in, not default).
//! - `serde` -- Enables canonical text (JSON / NDJSON) (de)serialization of
//!   [`Value`](value::Value) via the `serde` traits (external-tag single-key objects,
//!   decimal strings for wide numerics, base64 `Bytes`, order-preserving `Record`,
//!   `Extension` rejected).
//! - `ast-rkyv-no-span` -- Derives `rkyv::Archive` / `Serialize` / `Deserialize` for AST types and related
//!   values; source [`Span`](token::Span) fields are omitted from the archived form (`rkyv::with::Skip`).
//!   Use [`rkyv_from_aligned_bytes`] when the buffer is already root-aligned (e.g. fresh
//!   `rkyv::to_bytes` output or bytes copied into [`AlignedVec`](rkyv::util::AlignedVec) at a
//!   storage boundary). Use [`rkyv_from_wire_bytes`] for wire-format subslices and any buffer
//!   whose alignment is not guaranteed (copies on wasm32 when needed; native fast path when
//!   aligned).
//!   rkyv-deserialized [`Value::Extension`](value::Value::Extension) wire bytes need a registered
//!   [`ExtensionBinaryDecode`](value::ExtensionBinaryDecode) — see [`try_install_global_rkyv_extension_binary_decode`].

#![expect(
    clippy::allow_attributes,
    clippy::allow_attributes_without_reason,
    clippy::as_conversions,
    clippy::assigning_clones,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::doc_markdown,
    clippy::exhaustive_structs,
    clippy::expect_used,
    clippy::fn_params_excessive_bools,
    clippy::indexing_slicing,
    clippy::items_after_statements,
    clippy::manual_let_else,
    clippy::map_unwrap_or,
    clippy::match_same_arms,
    clippy::match_wildcard_for_single_variants,
    clippy::missing_errors_doc,
    clippy::must_use_candidate,
    clippy::needless_pass_by_value,
    clippy::nonminimal_bool,
    clippy::ref_option,
    clippy::return_self_not_must_use,
    clippy::single_match_else,
    clippy::struct_excessive_bools,
    clippy::too_many_lines,
    clippy::trivially_copy_pass_by_ref,
    clippy::unnecessary_trailing_comma,
    clippy::unnecessary_wraps,
    clippy::unreadable_literal,
    clippy::unused_self,
    clippy::used_underscore_binding,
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
        unused_extern_crates,
        reason = "existing violations; remove each lint as the crate becomes clean of it"
    )
)]
#![cfg_attr(
    test,
    expect(
        clippy::format_push_string,
        clippy::unnecessary_literal_bound,
        unsafe_code,
        reason = "existing violations; remove each lint as the crate becomes clean of it"
    )
)]
#![cfg_attr(feature = "f128", feature(f128))]
#![cfg_attr(feature = "ast-rkyv-no-span", feature(trivial_bounds))]

extern crate self as gleaph_gql;

/// Maximum number of hops in the bounded `EXISTS` clause of a conditional GRANT policy
/// (ADR 0082): 1..=2 edges from the selector vertex.
///
/// This is the parser-side protocol bound. `gleaph-auth` enforces the same bound when it
/// validates and decodes stored policy chains; the Router has a consistency test because the
/// two crates cannot depend on each other.
#[cfg(feature = "gleaph")]
pub const MAX_CHAIN_HOPS: usize = 2;

#[doc(inline)]
pub use gleaph_gql_macros::define_gql_extension as gql_extension;

pub mod ast;
pub mod error;
pub mod extensions;
#[cfg(feature = "format")]
pub mod format;
pub mod highlight;
pub mod lexer;
/// Identifier length limits for properties, labels, and graph-type names.
pub mod name_limits;
pub mod numeric_ops;
pub mod parser;
/// Static classification of programs for authorization (data vs catalog modification).
pub mod program_modification;
pub mod token;
pub mod type_check;
pub mod validate;
pub mod value_index_key;
pub mod vendor_extension;

#[cfg(test)]
mod extension_macro_tests;

pub use error::{GqlError, GqlResult};
pub use gleaph_gql_value as value;
pub use parser::ParseResult;
#[cfg(feature = "join_hash")]
pub use value::join_hash::{hash_path_element_for_join, hash_value_for_join};
pub use value::numeric_order;
#[cfg(feature = "ast-rkyv-no-span")]
pub(crate) use value::rkyv_support;
pub use value::temporal;
pub use value::types;
pub use value::{
    DenyExtensionBinaryDecode, ExtensionBinaryDecode, ExtensionSortableKey, ExtensionValue, Value,
    ValueBinaryError,
};
pub use value_index_key::{
    ValueIndexKeyError, index_key_bytes_to_value, range_bounds, range_bounds_for_encoded_key,
    text_prefix_range_bounds, text_prefix_range_bounds_for_encoded_key, value_to_index_key_bytes,
};

#[cfg(feature = "format")]
pub use format::{
    ClauseBreakPolicy, FormatError, FormatOptions, ItemBreakPolicy, KeywordCase, format_program,
    format_query,
};

#[cfg(feature = "ast-rkyv-no-span")]
pub use rkyv_support::{
    GlobalRkyvExtensionDecodeAlreadyInstalled, RKYV_WIRE_ALIGN, RkyvExtensionDecodeScopeGuard,
    rkyv_from_aligned_bytes, rkyv_from_wire_bytes, try_install_global_rkyv_extension_binary_decode,
};
