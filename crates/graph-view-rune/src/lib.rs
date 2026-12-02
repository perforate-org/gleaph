//! Rune adapter for [`graph_view_core`].
//!
//! `panel` turns a core paint frame into a Rune `Shape` (nodes, edges, label rings, aggregate
//! density) and owns the camera, hit testing and keyboard cursor. `theme` is the console's APCA
//! palette: it derives every foreground from a seed and maps the result onto rune-kit's tokens.
//!
//! Nothing here depends on the console's screens; an application composes these two modules.

#![expect(
    clippy::as_conversions,
    clippy::assigning_clones,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::default_trait_access,
    clippy::doc_markdown,
    clippy::exhaustive_structs,
    clippy::expect_used,
    clippy::float_cmp,
    clippy::fn_params_excessive_bools,
    clippy::indexing_slicing,
    clippy::items_after_statements,
    clippy::many_single_char_names,
    clippy::missing_panics_doc,
    clippy::must_use_candidate,
    clippy::return_self_not_must_use,
    clippy::struct_excessive_bools,
    clippy::too_many_lines,
    missing_docs,
    unused_qualifications,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]
#![cfg_attr(
    not(test),
    expect(
        clippy::allow_attributes,
        clippy::allow_attributes_without_reason,
        clippy::enum_glob_use,
        reason = "existing violations; remove each lint as the crate becomes clean of it"
    )
)]
#![cfg_attr(
    test,
    expect(
        clippy::ignore_without_reason,
        reason = "existing violations; remove each lint as the crate becomes clean of it"
    )
)]

pub mod panel;
pub mod theme;
