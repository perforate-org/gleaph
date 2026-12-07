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
    /// When the seeds come from the walks of one arm of the plan's leading `IndexUnion`: that
    /// arm's position, the number of arms whose walks came before. A seed vertex an earlier arm
    /// covers was read in its walk, so the page skips it. `0` otherwise.
    pub union_arms_read: u32,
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

/// Where a page of an index-anchored read ended (ADR 0158): the Router reads the index's postings
/// in batches and seeds the shard with them, so its cursor names the walk (of the query's walks
/// in turn, one per `IN` value) and the posting its batch started after and, when the page ended
/// inside that batch, where in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexPagePosition {
    walk: u32,
    batch_after: Option<IndexPosting>,
    resume: Option<BatchResume>,
}

/// Where a page ended inside an index batch: the batch's postings before the one it ended on, and
/// the shard's [`PagePosition`] on that one. The count finds the posting again when its vertex
/// left the index between the pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BatchResume {
    hits_before: u32,
    at: PagePosition,
}

impl BatchResume {
    /// The page ended at `at`, after `hits_before` postings of its batch.
    #[must_use]
    pub const fn new(hits_before: u32, at: PagePosition) -> Self {
        Self { hits_before, at }
    }

    /// The batch's postings before the one the page ended on.
    #[must_use]
    pub const fn hits_before(self) -> u32 {
        self.hits_before
    }

    /// The shard's position on that posting's vertex.
    #[must_use]
    pub const fn at(self) -> PagePosition {
        self.at
    }
}

/// One index posting: its encoded property value and its vertex.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexPosting {
    value: Vec<u8>,
    vertex: GlobalVertexId,
}

impl IndexPosting {
    /// The posting of `vertex` under the encoded property `value`.
    #[must_use]
    pub const fn new(value: Vec<u8>, vertex: GlobalVertexId) -> Self {
        Self { value, vertex }
    }

    /// The encoded property value.
    #[must_use]
    pub fn value(&self) -> &[u8] {
        &self.value
    }

    /// The posting's vertex.
    #[must_use]
    pub const fn vertex(&self) -> GlobalVertexId {
        self.vertex
    }
}

/// Flag bits of [`IndexPagePosition::encode`]'s first byte.
const HAS_BATCH_AFTER: u8 = 1;
const HAS_RESUME: u8 = 2;

impl IndexPagePosition {
    /// The page starts in walk `walk`, in the batch after `batch_after` (the walk's start when
    /// `None`), at `resume` inside it (the batch's start when `None`).
    #[must_use]
    pub const fn new(
        walk: u32,
        batch_after: Option<IndexPosting>,
        resume: Option<BatchResume>,
    ) -> Self {
        Self {
            walk,
            batch_after,
            resume,
        }
    }

    /// Which of the query's index walks the page starts in.
    #[must_use]
    pub const fn walk(&self) -> u32 {
        self.walk
    }

    /// The posting the page's first batch starts after.
    #[must_use]
    pub const fn batch_after(&self) -> Option<&IndexPosting> {
        self.batch_after.as_ref()
    }

    /// Where the page starts inside its first batch.
    #[must_use]
    pub const fn resume(&self) -> Option<BatchResume> {
        self.resume
    }

    /// The opaque cursor a caller passes back for the next page: a flag byte, the walk (little
    /// endian), then the batch's
    /// posting (value length little endian, value, encoded vertex), then the position in it
    /// (postings before it little endian, then the shard's position).
    #[must_use]
    pub fn encode(&self, key: &ElementIdEncodingKey) -> Vec<u8> {
        let mut flags = 0;
        if self.batch_after.is_some() {
            flags |= HAS_BATCH_AFTER;
        }
        if self.resume.is_some() {
            flags |= HAS_RESUME;
        }
        let mut out = vec![flags];
        out.extend_from_slice(&self.walk.to_le_bytes());
        if let Some(posting) = &self.batch_after {
            // An index key is far below 4 GiB (`MAX_INDEX_VALUE_KEY_BYTES`).
            let len = u32::try_from(posting.value.len()).unwrap_or(u32::MAX);
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&posting.value);
            out.extend_from_slice(&encode_global_vertex_id(key, posting.vertex).0);
        }
        if let Some(resume) = self.resume {
            out.extend_from_slice(&resume.hits_before.to_le_bytes());
            out.extend_from_slice(&resume.at.encode(key));
        }
        out
    }

    /// Reads a cursor [`Self::encode`] wrote with the same key.
    ///
    /// # Errors
    ///
    /// [`PageCursorError`] when `bytes` is not a cursor of this layout.
    pub fn decode(bytes: &[u8], key: &ElementIdEncodingKey) -> Result<Self, PageCursorError> {
        let (&flags, rest) = bytes.split_first().ok_or(PageCursorError)?;
        if flags & !(HAS_BATCH_AFTER | HAS_RESUME) != 0 {
            return Err(PageCursorError);
        }
        let (walk, mut rest) = rest.split_first_chunk::<4>().ok_or(PageCursorError)?;
        let walk = u32::from_le_bytes(*walk);
        let batch_after = if flags & HAS_BATCH_AFTER == 0 {
            None
        } else {
            let (len, tail) = rest.split_first_chunk::<4>().ok_or(PageCursorError)?;
            let len = usize::try_from(u32::from_le_bytes(*len)).map_err(|_| PageCursorError)?;
            let value = tail.get(..len).ok_or(PageCursorError)?;
            let tail = tail.get(len..).ok_or(PageCursorError)?;
            let (vertex, tail) = tail
                .split_first_chunk::<ENCODED_VERTEX_ID_BYTES>()
                .ok_or(PageCursorError)?;
            rest = tail;
            Some(IndexPosting {
                value: value.to_vec(),
                vertex: decode_global_vertex_id(key, EncodedVertexId(*vertex)),
            })
        };
        let resume = if flags & HAS_RESUME == 0 {
            if !rest.is_empty() {
                return Err(PageCursorError);
            }
            None
        } else {
            let (hits_before, at) = rest.split_first_chunk::<4>().ok_or(PageCursorError)?;
            Some(BatchResume {
                hits_before: u32::from_le_bytes(*hits_before),
                at: PagePosition::decode(at, key)?,
            })
        };
        Ok(Self {
            walk,
            batch_after,
            resume,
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

    fn posting(value: &[u8], local: u32) -> IndexPosting {
        IndexPosting::new(
            value.to_vec(),
            GlobalVertexId::new(ShardId::new(3), LocalVertexId::new(local)),
        )
    }

    #[test]
    fn index_cursor_round_trips_every_shape() {
        let key = ElementIdEncodingKey::host_test_fixture();
        for batch_after in [
            None,
            Some(posting(&[], 0)),
            Some(posting(b"\x06abc\0\0", 77)),
        ] {
            for resume in [None, Some(BatchResume::new(4, position(5, 2)))] {
                for walk in [0, 3, u32::MAX] {
                    let cursor = IndexPagePosition::new(walk, batch_after.clone(), resume);
                    assert_eq!(
                        IndexPagePosition::decode(&cursor.encode(&key), &key),
                        Ok(cursor)
                    );
                }
            }
        }
    }

    #[test]
    fn malformed_index_cursors_are_rejected() {
        let key = ElementIdEncodingKey::host_test_fixture();
        let cursor = IndexPagePosition::new(
            2,
            Some(posting(b"v", 1)),
            Some(BatchResume::new(1, position(2, 3))),
        )
        .encode(&key);
        for cut in 0..cursor.len() {
            assert_eq!(
                IndexPagePosition::decode(cursor.get(..cut).unwrap_or(&[]), &key),
                Err(PageCursorError),
                "{cut}"
            );
        }
        assert_eq!(IndexPagePosition::decode(&[4], &key), Err(PageCursorError));
        assert_eq!(
            IndexPagePosition::decode(&[0, 0, 0, 0, 0, 0], &key),
            Err(PageCursorError)
        );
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
