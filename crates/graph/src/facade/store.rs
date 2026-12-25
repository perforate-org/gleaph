//! Stateless facade over graph storage thread-locals.
//!
//! `GraphStore` is the public coordination point for operations that need to
//! touch multiple stable structures in a consistent order. It intentionally
//! carries no fields; all state lives in the canister-local stable structures
//! initialized in [`super::stable`].
//!
//! Storage domains (Phase 2 module map):
//! - **adjacency** — `adjacency` (edge insert/delete commit), `edge_insert`, `edge_scan`, `edge_counterpart`, `edge_logical`, `delete`
//! - **properties** — `properties` (write commit), `vertex_properties`, `edge_properties`, `catalogs`
//! - **labels** — `labels` (write commit), `vertex_labels`
//! - **vertex delete** — `vertex_delete` (sidecar clear and detach delete commit)
//! - **edge profiles** — `edge_profiles` (profile install/update commits), `edge_inline_property` (public update API)
//! - **local indexes** — `local_indexes` (equality posting commits), `edge_counterpart` (lookup)
//! - **label stats projection** — `label_stats_delta`
//! - **sidecars** — `sidecar` (coordinates property and local-index derived state)
//! - **maintenance** — `maintenance`

mod adjacency;
mod catalogs;
mod counterpart;
mod default_fill;
mod delete;
mod derived_index_outbox;
mod edge_alias;
mod edge_inline_property;
mod edge_insert;
mod edge_profiles;
mod edge_properties;
mod edge_scan;
mod error;
mod handle;
pub(crate) mod helpers;
mod index_build_admission;
mod index_pending_floor;
#[cfg(any(test, all(feature = "canbench", target_family = "wasm")))]
mod inline_update_fixture;
mod label_stats_delta;
pub(crate) use column_scan::{ColumnRange, Comparison};
pub(crate) use label_stats_delta::JournalDelta;
pub(crate) use local_indexes::PerVertexPosting;
pub(crate) use vertex_properties::PropertyNames;
mod column_scan;
mod labels;
mod local_indexes;
mod local_unique;
mod lookup;
mod maintenance;
mod metadata;
mod pending_purge;
mod properties;
pub(crate) mod rank_keepers;
pub(crate) mod remote_edge;
mod repair_journal;
mod search_expand;
mod sidecar;
#[cfg(test)]
mod tests;
mod unique_effect_outbox;
mod vertex;
mod vertex_delete;
mod vertex_labels;
mod vertex_properties;
mod vertex_values;

pub use error::GraphStoreError;
pub use handle::EdgeHandle;
pub use helpers::{canonical_undirected_owner, catalog_edge_label_from_wire};
pub(crate) use index_build_admission::{FencedTransition, PlannedBuildEnvelope};
pub use maintenance::{BulkIngestFinalizeReport, BulkIngestFinalizeSpec, MaintenanceBudget};
pub(crate) use pending_purge::vertex_hidden_by_pending_purge;

/// Stateless facade over graph storage thread-locals.
#[derive(Clone, Copy, Debug, Default)]
pub struct GraphStore;
