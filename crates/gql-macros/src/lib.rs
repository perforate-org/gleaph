//! Proc macros for `gleaph-gql`.

#![expect(
    clippy::too_many_lines,
    clippy::unnecessary_wraps,
    clippy::wildcard_enum_match_arm,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]

use proc_macro::TokenStream;

mod gql_extension_impl;

/// Declares vendor GQL extensions: wire [`ExtensionValue`](::gleaph_gql::value::ExtensionValue)
/// types, binary decode tables, optional expression intrinsics, and optional path extensions.
///
/// See `gleaph_gql::extensions` module documentation for the DSL.
#[proc_macro]
pub fn define_gql_extension(input: TokenStream) -> TokenStream {
    gql_extension_impl::expand(input)
}
