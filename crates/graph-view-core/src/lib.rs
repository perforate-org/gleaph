//! Renderer-agnostic graph visualization core.
//!
//! This crate owns everything about a graph view that does not depend on how it is drawn: the
//! logical-to-visual graph projection, the layout session, the paint frame (culling, level of
//! detail, label budgets), hit testing, viewport and interaction state, and the wire form used to
//! hand a frame to another thread or process.
//!
//! It exists so a host can render a graph without adopting a particular UI toolkit: `gpui-graph`
//! is the GPUI adapter, a Rune console is another. The split is what keeps the invariants (which
//! primitives exist, what "visible" means, which label wins a collision, what a stale layout step
//! is) in one place instead of one per toolkit.
//!
//! ```text
//! Graph + GraphBatch ──▶ GraphScene (positions, layout session, revisions)
//!                              │ sync_runtime
//!                              ▼
//!                     build_paint_frame  ──▶ PaintFrame ──▶ host draws it
//!                              │
//!                        hit_test / Viewport / interaction
//! ```

#![expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::default_trait_access,
    clippy::doc_markdown,
    clippy::exhaustive_structs,
    clippy::expect_used,
    clippy::fn_params_excessive_bools,
    clippy::indexing_slicing,
    clippy::items_after_statements,
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::must_use_candidate,
    clippy::needless_pass_by_value,
    clippy::partial_pub_fields,
    clippy::return_self_not_must_use,
    clippy::struct_excessive_bools,
    clippy::too_many_lines,
    clippy::unreadable_literal,
    clippy::unused_self,
    clippy::unwrap_used,
    elided_lifetimes_in_paths,
    missing_docs,
    unused_qualifications,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]
#![cfg_attr(
    target_family = "wasm",
    expect(
        unreachable_pub,
        reason = "existing violations; remove each lint as the crate becomes clean of it"
    )
)]
#![cfg_attr(
    test,
    expect(
        clippy::float_cmp,
        clippy::ignore_without_reason,
        clippy::manual_assert_eq,
        clippy::many_single_char_names,
        clippy::trivially_copy_pass_by_ref,
        clippy::unnecessary_wraps,
        clippy::wildcard_enum_match_arm,
        unreachable_pub,
        reason = "existing violations; remove each lint as the crate becomes clean of it"
    )
)]

pub mod color;
pub mod frame_source;
pub mod graph;
pub mod hash;
pub mod hit_test;
pub mod interaction;
pub mod keyed_graph;
pub mod label_layout;
pub mod layout;
pub mod paint;
pub mod patch;
pub mod runtime;
pub mod scene;
pub mod style;
pub mod viewport;
pub mod worker;

pub use color::{Color, FontSize, LabelStyle, hsla, white};
pub use frame_source::{FrameSource, PaintFrameWire, transform_paint_frame};
pub use graph::{EdgeDirection, EdgeId, Graph, GraphDelta, NodeId};
pub use hash::DefaultBuildHasher;
pub use hit_test::{HitTestResult, hit_test, hit_test_frame};
pub use interaction::{GraphEvent, Hover, MouseButton, Selection};
pub use keyed_graph::KeyedGraph;
pub use layout::{
    FixedLayout, ForceAtlas2, LayoutBudget, LayoutController, LayoutEngine, LayoutGraph,
    LayoutIndex, LayoutProgress, LayoutRunState, LayoutSource, LayoutState, LayoutSync, Placement,
    Rng, SccLayoutEngine,
};
pub use paint::{
    EdgeOverlay, IndexedPaintFrameInput, NodeOverlay, OverlayCategory, PaintEdge, PaintEdgeLabel,
    PaintEdgeSplat, PaintFrame, PaintFrameInput, PaintLabel, PaintNode, build_indexed_paint_frame,
    build_paint_frame,
};
pub use patch::{EdgePatch, GraphBatch, GraphPatch, NodePatch};
pub use runtime::{GraphRuntime, SyncedGraphRuntime};
pub use scene::{EdgeSceneState, GraphScene, NodeSceneState};
pub use style::{ArrowShape, GraphStyle};
pub use viewport::{Viewport, WorldBounds};
pub use worker::{FromWorker, SceneMutation, ToWorker, WorkerBackend, WorkerChannel, WorkerInbox};
