//! Paged reads (ADR 0158): a read query returned one page at a time, each page resuming where the
//! previous one ended instead of skipping its rows again.
//!
//! The Router passes a [`PageRequest`] with the plan; the shard starts the plan's leading vertex
//! scan at the request's position and answers with the position its last row came from. The
//! position travels to the caller as an opaque cursor whose vertex is encoded with the graph's
//! element-id key, as `ELEMENT_ID` encodes it, so no local vertex number leaves the Router.

use std::fmt;

use candid::CandidType;
use serde::{Deserialize, Serialize};

use crate::federation::{
    ENCODED_VERTEX_ID_BYTES, ElementIdEncodingKey, EncodedVertexId, GlobalVertexId,
    decode_global_vertex_id, encode_global_vertex_id,
};

/// Router → shard: run the read plan as one page.
#[derive(Clone, Debug, Default, PartialEq, Eq, CandidType, Serialize, Deserialize)]
pub struct PageRequest {
    /// The cursor the previous page returned; `None` for the first page.
    pub after: Option<Vec<u8>>,
}

/// Prefix of the shard's error for a plan that cannot run as a page: the Router answers it with
/// `NotImplemented`, so a caller can fall back to `OFFSET`.
pub const NOT_PAGEABLE_WIRE_PREFIX: &str = "not pageable: ";

/// Where a page ended: the leading scan's vertex and how many rows that vertex had produced up to
/// the end of the page (one vertex may produce several rows through an expansion).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PagePosition {
    anchor: GlobalVertexId,
    rows: u32,
}

/// Encoded vertex id, then the row count (little endian).
const CURSOR_BYTES: usize = ENCODED_VERTEX_ID_BYTES + 4;

impl PagePosition {
    /// The position after `rows` rows of the scan's vertex `anchor`.
    #[must_use]
    pub const fn new(anchor: GlobalVertexId, rows: u32) -> Self {
        Self { anchor, rows }
    }

    /// The leading scan's vertex the page ended on.
    #[must_use]
    pub const fn anchor(self) -> GlobalVertexId {
        self.anchor
    }

    /// Rows that vertex had produced, the ones the next page skips.
    #[must_use]
    pub const fn rows(self) -> u32 {
        self.rows
    }

    /// The opaque cursor a caller passes back for the next page.
    #[must_use]
    pub fn encode(self, key: &ElementIdEncodingKey) -> Vec<u8> {
        let mut out = Vec::with_capacity(CURSOR_BYTES);
        out.extend_from_slice(&encode_global_vertex_id(key, self.anchor).0);
        out.extend_from_slice(&self.rows.to_le_bytes());
        out
    }

    /// Reads a cursor [`Self::encode`] wrote with the same key.
    ///
    /// # Errors
    ///
    /// [`PageCursorError`] when `bytes` is not a cursor of this layout.
    pub fn decode(bytes: &[u8], key: &ElementIdEncodingKey) -> Result<Self, PageCursorError> {
        let (vertex, rows) = bytes
            .split_first_chunk::<ENCODED_VERTEX_ID_BYTES>()
            .ok_or(PageCursorError)?;
        let rows: [u8; 4] = rows.try_into().map_err(|_| PageCursorError)?;
        Ok(Self {
            anchor: decode_global_vertex_id(key, EncodedVertexId(*vertex)),
            rows: u32::from_le_bytes(rows),
        })
    }
}

/// A page cursor that cannot be read: not the length of one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageCursorError;

impl fmt::Display for PageCursorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("malformed page cursor")
    }
}

impl std::error::Error for PageCursorError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::federation::{LocalVertexId, ShardId};

    fn position(local: u32, rows: u32) -> PagePosition {
        PagePosition::new(
            GlobalVertexId::new(ShardId::new(3), LocalVertexId::new(local)),
            rows,
        )
    }

    #[test]
    fn cursor_round_trips_under_its_key() {
        let key = ElementIdEncodingKey::host_test_fixture();
        for (local, rows) in [(0, 0), (1, 7), (u32::MAX, u32::MAX)] {
            let cursor = position(local, rows).encode(&key);
            assert_eq!(cursor.len(), CURSOR_BYTES);
            assert_eq!(
                PagePosition::decode(&cursor, &key),
                Ok(position(local, rows))
            );
        }
    }

    #[test]
    fn cursor_hides_the_local_vertex_number() {
        let key = ElementIdEncodingKey::host_test_fixture();
        let cursor = position(42, 0).encode(&key);
        assert_ne!(cursor.get(4..8), Some(&42u32.to_le_bytes()[..]));
    }

    #[test]
    fn malformed_cursors_are_rejected() {
        let key = ElementIdEncodingKey::host_test_fixture();
        let cursor = position(9, 1).encode(&key);
        assert_eq!(PagePosition::decode(&[], &key), Err(PageCursorError));
        assert_eq!(
            PagePosition::decode(cursor.get(..cursor.len() - 1).unwrap_or(&[]), &key),
            Err(PageCursorError)
        );
        let mut longer = cursor.clone();
        longer.push(0);
        assert_eq!(PagePosition::decode(&longer, &key), Err(PageCursorError));
    }
}
