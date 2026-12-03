//! Wire types for cross-shard expand (graph canister query API).

use candid::CandidType;
use serde::{Deserialize, Serialize};
use std::fmt;

use super::{GlobalVertexId, LocalVertexId, ShardId};
use crate::entry::EdgeInlinePropertyBytes;

/// Maximum edge-inline-property-bytes bytes carried by one federated expand hit.
pub const MAX_FEDERATED_EXPAND_INLINE_PROPERTY_BYTE_WIDTH: u16 = 4096;

/// Direction of a federated expand probe on a graph shard.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub enum FederatedExpandDirection {
    /// Reverse expand: predecessors visible on this shard (`in_edges` or forward-to-remote scan).
    Incoming,
    /// Forward expand: successors on the authoritative shard (`out_edges` only).
    Outgoing,
    /// Undirected expand: incident undirected edges on the authoritative shard plus cross-shard scans
    /// to a remote ref when the probe vertex is not local.
    Undirected,
}

/// Neighbor enumeration for one global vertex on one graph shard.
#[derive(Clone, Copy, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct FederatedExpandArgs {
    pub vertex_id: GlobalVertexId,
    pub direction: FederatedExpandDirection,
    /// When set, only edges with this LARA `Edge.label_id` are returned.
    pub label_id_raw: Option<u16>,
}

/// Rejects oversize federated expand value payloads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FederatedExpandInlinePropertyBytesError {
    InlinePropertyBytesBytesTooLong { len: usize, max: u16 },
}

impl std::fmt::Display for FederatedExpandInlinePropertyBytesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InlinePropertyBytesBytesTooLong { len, max } => {
                write!(
                    f,
                    "federated expand inline_property_bytes length {len} exceeds max {max}"
                )
            }
        }
    }
}

impl std::error::Error for FederatedExpandInlinePropertyBytesError {}

/// One half-edge visible on the responding shard.
#[derive(Clone, Debug, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct FederatedExpandNeighbor {
    pub shard_id: ShardId,
    pub neighbor_vertex_id: GlobalVertexId,
    pub neighbor_local_vertex_id: LocalVertexId,
    /// Local id of the probe vertex when authoritative on this shard; else `0`.
    pub anchor_local_vertex_id: LocalVertexId,
    pub label_id_raw: u16,
    pub slot_index: u32,
    pub inline_property_bytes: Vec<u8>,
}

impl FederatedExpandNeighbor {
    #[inline]
    #[must_use]
    pub fn inline_property(&self) -> EdgeInlinePropertyBytes {
        EdgeInlinePropertyBytes::from_slice(&self.inline_property_bytes)
    }

    #[inline]
    #[must_use]
    pub fn from_inline_property(mut self, value: EdgeInlinePropertyBytes) -> Self {
        self.inline_property_bytes = value.as_slice().to_vec();
        self
    }

    #[inline]
    #[must_use]
    pub fn inline_property_len(&self) -> usize {
        self.inline_property_bytes.len()
    }

    /// Bounds-checks [`Self::inline_property_bytes`] before returning neighbors on the wire.
    pub fn validate_wire(&self) -> Result<(), FederatedExpandInlinePropertyBytesError> {
        let len = self.inline_property_bytes.len();
        if len > usize::from(MAX_FEDERATED_EXPAND_INLINE_PROPERTY_BYTE_WIDTH) {
            return Err(
                FederatedExpandInlinePropertyBytesError::InlinePropertyBytesBytesTooLong {
                    len,
                    max: MAX_FEDERATED_EXPAND_INLINE_PROPERTY_BYTE_WIDTH,
                },
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::federation::ShardId;
    use candid::{Decode, Encode};

    #[test]
    fn federated_expand_neighbor_inline_property_roundtrip() {
        let neighbor = FederatedExpandNeighbor {
            shard_id: ShardId::new(1),
            neighbor_vertex_id: GlobalVertexId::new(ShardId::new(1), 2.into()),
            neighbor_local_vertex_id: 3.into(),
            anchor_local_vertex_id: 4.into(),
            label_id_raw: 5,
            slot_index: 6,
            inline_property_bytes: vec![9, 8],
        };
        let inline_property = neighbor.inline_property();
        let restored = FederatedExpandNeighbor {
            shard_id: ShardId::new(1),
            neighbor_vertex_id: GlobalVertexId::new(ShardId::new(1), 2.into()),
            neighbor_local_vertex_id: 3.into(),
            anchor_local_vertex_id: 4.into(),
            label_id_raw: 5,
            slot_index: 6,
            inline_property_bytes: Vec::new(),
        }
        .from_inline_property(inline_property);
        assert_eq!(restored.inline_property_bytes, vec![9, 8]);
        // Candid round-trip preserves inline property bytes bytes.
        let encoded = Encode!(&neighbor).expect("encode");
        let decoded: FederatedExpandNeighbor =
            Decode!(&encoded, FederatedExpandNeighbor).expect("decode");
        assert_eq!(
            decoded.inline_property_bytes,
            neighbor.inline_property_bytes
        );
    }

    #[test]
    fn inline_property_bytes_reject_over_max_width() {
        let oversized = vec![0u8; usize::from(MAX_FEDERATED_EXPAND_INLINE_PROPERTY_BYTE_WIDTH) + 1];
        let neighbor = FederatedExpandNeighbor {
            shard_id: ShardId::new(0),
            neighbor_vertex_id: GlobalVertexId::new(ShardId::new(0), 0.into()),
            neighbor_local_vertex_id: 0.into(),
            anchor_local_vertex_id: 0.into(),
            label_id_raw: 0,
            slot_index: 0,
            inline_property_bytes: oversized,
        };
        assert!(matches!(
            neighbor.validate_wire(),
            Err(FederatedExpandInlinePropertyBytesError::InlinePropertyBytesBytesTooLong { .. })
        ));
    }

    #[test]
    fn federated_expand_neighbor_candid_roundtrip_validates() {
        let neighbor = FederatedExpandNeighbor {
            shard_id: ShardId::new(1),
            neighbor_vertex_id: GlobalVertexId::new(ShardId::new(1), 2.into()),
            neighbor_local_vertex_id: 3.into(),
            anchor_local_vertex_id: 4.into(),
            label_id_raw: 5,
            slot_index: 6,
            inline_property_bytes: vec![1, 2, 3],
        };
        neighbor
            .validate_wire()
            .expect("valid inline property bytes");
        let bytes = Encode!(&neighbor).expect("encode");
        let decoded: FederatedExpandNeighbor =
            Decode!(&bytes, FederatedExpandNeighbor).expect("decode");
        decoded
            .validate_wire()
            .expect("decoded inline property bytes valid");
        assert_eq!(
            decoded.inline_property_bytes,
            neighbor.inline_property_bytes
        );
    }
}
