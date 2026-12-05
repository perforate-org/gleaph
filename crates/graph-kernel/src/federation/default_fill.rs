//! Router → graph shard: write a property's default into the vertices that existed when the
//! property was added (ADR 0149).

use crate::entry::{PropertyId, VertexLabelId};
use candid::CandidType;
use serde::{Deserialize, Serialize};

/// Identifies one fill across the Router and every shard of its graph. The Router allocates it
/// once, so a shard tells a retried step of the same fill from a new fill of the same property.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, CandidType, Serialize, Deserialize,
)]
pub struct DefaultFillId(u64);

impl DefaultFillId {
    #[must_use]
    pub const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }

    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }
}

/// What one step does to a fill.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub enum DefaultFillAction {
    /// Fill at most this many vertices, starting the fill on the shard's first step.
    Advance { max_vertices: u32 },
    /// Stop the fill: the property or its label left the graph type first.
    Abort,
}

/// One step of a default fill on a graph shard.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct DefaultFillStep {
    pub fill: DefaultFillId,
    /// The label whose vertices take the default.
    pub label: VertexLabelId,
    pub property: PropertyId,
    /// The default, as `leaph_gql::Value` binary bytes.
    pub value: Vec<u8>,
    pub action: DefaultFillAction,
}

/// A default fill step with the indexed-property catalog the shard writes under (ADR 0023).
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct DefaultFillRequest {
    pub step: DefaultFillStep,
    pub catalog: crate::index::IndexedPropertyCatalog,
}

/// Where a fill stands on a shard after a step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct DefaultFillProgress {
    /// Vertices this step gave the default.
    pub filled: u32,
    /// Whether the shard has no more vertices to fill (or the fill was aborted).
    pub finished: DefaultFillFinish,
}

/// Whether a fill has more work on a shard.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub enum DefaultFillFinish {
    /// More vertices remain; step again.
    Continuing,
    /// Every vertex is filled or skipped.
    Finished,
    /// The fill was aborted; nothing more is written.
    Aborted,
}
