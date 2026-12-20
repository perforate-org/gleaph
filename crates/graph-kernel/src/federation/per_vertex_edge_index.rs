//! Router → graph shard: build a per-vertex edge index from the edges a shard already holds, or
//! take a dropped one's postings away (ADR 0173).

use crate::entry::{EdgeLabelId, PropertyId};
use crate::index::{IndexedPropertyCatalog, PhysicalIndexId};
use candid::CandidType;
use serde::{Deserialize, Serialize};

/// What one step does to a per-vertex edge index on a shard.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub enum PerVertexEdgeIndexAction {
    /// Post the shard's existing edges, whole owners at a time, until at least this many are
    /// posted; the first step starts the build.
    Build { max_edges: u32 },
    /// Remove at most this many postings of a dropped index, and its build record once none is
    /// left.
    Drop { max_postings: u32 },
}

/// One step on one per-vertex edge index.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct PerVertexEdgeIndexStep {
    pub physical_index_id: PhysicalIndexId,
    /// The catalog label of the edges the index holds.
    pub label: EdgeLabelId,
    pub property: PropertyId,
    pub action: PerVertexEdgeIndexAction,
}

/// A step with the indexed-property catalog the shard writes under (ADR 0023).
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct PerVertexEdgeIndexRequest {
    pub step: PerVertexEdgeIndexStep,
    pub catalog: IndexedPropertyCatalog,
}

/// Whether a step left work on the shard.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub enum PerVertexEdgeIndexProgress {
    /// Step again.
    Continuing,
    /// Built: every edge is posted, and writes keep it so. Or dropped: nothing is left.
    Finished,
}
