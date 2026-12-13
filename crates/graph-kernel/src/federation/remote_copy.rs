//! The copy of a remote edge that one Graph shard leaves for another to write (ADR 0161).
//!
//! A remote edge keeps a copy on each of its two shards. The shard that writes the edge's home
//! copy pins, in the same canonical segment, the mirror copy the other shard owes; the Router
//! delivers it there and acks it here. The receiving shard applies each copy once, by its
//! [`RemoteCopyId`] and the sending shard.

use candid::CandidType;
use serde::{Deserialize, Serialize};

use crate::entry::{EdgeDirectedness, EdgeLabelId};
use crate::federation::{GlobalVertexId, ShardId};
use crate::plan_exec::MutationId;

/// Identity of one pinned copy on its sending shard: the mutation that pinned it and a number
/// the shard never gives twice, so no two copies a shard sends share an id, even within one
/// mutation over several messages.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, CandidType, Serialize, Deserialize,
)]
pub struct RemoteCopyId {
    pub mutation_id: MutationId,
    pub sequence: u64,
}

/// What the receiving shard does with the copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub enum RemoteCopyOp {
    /// Write the copy.
    Insert,
    /// Remove the copy at `rank` among its parallel edges, the rank the home copy had.
    Delete { rank: u32 },
}

/// What one shard owes another of the remote edges between them.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub enum RemoteCopy {
    /// The mirror copy of one edge whose home copy the sending shard wrote or removed.
    Edge(RemoteEdgeCopy),
    /// The vertex of the sending shard is gone (`DETACH DELETE`): the receiving shard removes
    /// every edge of the vertex's proxy, the home copies among them with what they carry, then
    /// the proxy, and writes no later copy that names the vertex.
    Detach(GlobalVertexId),
}

/// One copy of a remote edge, by its global ends: `source` and `target` of a directed edge, the
/// two ends of an undirected one.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct RemoteEdgeCopy {
    pub op: RemoteCopyOp,
    pub source: GlobalVertexId,
    pub target: GlobalVertexId,
    pub directedness: EdgeDirectedness,
    pub label: Option<EdgeLabelId>,
    pub inline_property_bytes: Vec<u8>,
}

/// A pinned copy and the shard that owes it.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct RemoteCopyEffect {
    pub id: RemoteCopyId,
    pub to_shard: ShardId,
    pub copy: RemoteCopy,
}

/// What the receiving shard did with one copy.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub enum RemoteCopyApplied {
    /// The copy is written, now or before: the sending shard may unpin it.
    Written,
    /// The copy cannot be written, for good; it stays pinned on the sending shard.
    Refused { detail: String },
}
