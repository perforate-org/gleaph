//! Paged reads whose leading pattern an index answers (ADR 0158).
//!
//! The Router reads the index's postings in batches, in index key order, and seeds the shard with
//! them; the shard runs the page over the seeds and says where it ended. The cursor names the
//! posting the page's first batch starts after and the place in that batch where the page ended,
//! so the next page reads the batch again from the index and goes on from that place.

use gleaph_graph_kernel::federation::{GlobalVertexId, LocalVertexId};
use gleaph_graph_kernel::index::{
    PostingHit, PostingHitPage, PostingRangeRequest, PropertyPostingCursor,
};
use gleaph_graph_kernel::page::{BatchResume, IndexPagePosition, IndexPosting, PagePosition};

use crate::index_lookup::{IndexLookup, PropertyPageRequest, PropertyWalk};
use crate::seed::{IndexAnchor, SeedAnchorSet};
use crate::state::RouterError;

/// Postings read from the index per call.
const BATCH_HITS: u32 = 256;

/// A page reads further batches while it holds fewer postings than this, so a page that ended
/// late in its batch still finds a page's worth of postings after that place.
const REFILL_BELOW: usize = 128;

/// Index calls one page may make, for a label that leaves out most of a walk's postings.
const MAX_BATCHES: usize = 8;

/// One property index walk a paged read follows: the leading pattern's only index anchor, with
/// the label it also asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IndexPageWalk {
    physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId,
    property_id: u32,
    walk: PropertyWalk,
    vertex_label_id: Option<u32>,
}

fn not_pageable(reason: &str) -> RouterError {
    RouterError::NotImplemented(format!("this query cannot be paged: {reason}"))
}

impl IndexPageWalk {
    /// The walk that answers `set`; `None` when no posting can match its bound.
    ///
    /// # Errors
    ///
    /// [`RouterError::NotImplemented`] for a leading pattern that is not one variable answered by
    /// one equality, range or prefix index anchor, with at most one label.
    pub(crate) fn from_seed_set(set: &SeedAnchorSet) -> Result<Option<Self>, RouterError> {
        let [variable] = set.variables.as_slice() else {
            return Err(not_pageable(
                "a paged index read anchors one variable on one property index",
            ));
        };
        let mut property = None;
        let mut vertex_label_id = None;
        for anchor in &variable.anchors {
            match anchor {
                IndexAnchor::Label {
                    vertex_label_id: label,
                    ..
                } if vertex_label_id.is_none() => vertex_label_id = Some(*label),
                IndexAnchor::Equal(_) | IndexAnchor::Range(_) | IndexAnchor::Prefix(_)
                    if property.is_none() =>
                {
                    property = Some(anchor);
                }
                _ => {
                    return Err(not_pageable(
                        "a paged index read follows one property index and at most one label",
                    ));
                }
            }
        }
        let Some(property) = property else {
            return Err(not_pageable(
                "a paged index read follows one property index",
            ));
        };
        let (physical_index_id, property_id, walk) = match property {
            IndexAnchor::Equal(probe) => (
                probe.physical_index_id,
                probe.property_id,
                PropertyWalk::Equal(probe.payload_bytes.clone()),
            ),
            IndexAnchor::Range(probe) => {
                let (low, high) = leaph_gql::value_index_key::range_bounds_for_encoded_key(
                    &probe.bound_bytes,
                    probe.bound.to_cmp(),
                )
                .map_err(|e| {
                    RouterError::InvalidArgument(format!(
                        "range seed probe bound is not supported: {e}"
                    ))
                })?;
                if low >= high {
                    return Ok(None);
                }
                (
                    probe.physical_index_id,
                    probe.property_id,
                    PropertyWalk::Range(PostingRangeRequest::Between { low, high }),
                )
            }
            IndexAnchor::Prefix(probe) => {
                let (low, high) =
                    leaph_gql::value_index_key::text_prefix_range_bounds_for_encoded_key(
                        &probe.pattern_bytes,
                    )
                    .map_err(|e| {
                        RouterError::InvalidArgument(format!(
                            "prefix seed probe pattern is not supported: {e}"
                        ))
                    })?;
                (
                    probe.physical_index_id,
                    probe.property_id,
                    PropertyWalk::Range(PostingRangeRequest::Between { low, high }),
                )
            }
            _ => {
                return Err(not_pageable(
                    "a paged index read follows one property index",
                ));
            }
        };
        Ok(Some(Self {
            physical_index_id,
            property_id,
            walk,
            vertex_label_id,
        }))
    }

    /// The postings of the page that starts at `start` (the walk's start when `None`).
    ///
    /// # Errors
    ///
    /// What the index returns.
    pub(crate) async fn read<I: IndexLookup + ?Sized>(
        &self,
        index: &I,
        start: Option<&IndexPagePosition>,
    ) -> Result<IndexPage, String> {
        let mut after = start
            .and_then(IndexPagePosition::batch_after)
            .map(posting_cursor);
        let mut resume = start.and_then(IndexPagePosition::resume);
        let mut page = IndexPage::default();
        loop {
            let batch = index
                .lookup_property_page(PropertyPageRequest {
                    physical_index_id: self.physical_index_id,
                    property_id: self.property_id,
                    walk: self.walk.clone(),
                    vertex_label_id: self.vertex_label_id,
                    after: after.clone(),
                    limit: BATCH_HITS,
                })
                .await?;
            match page.push(after, batch, resume.take()) {
                Some(next) => after = Some(next),
                None => return Ok(page),
            }
        }
    }
}

/// One batch of postings a page read.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Batch {
    /// The posting the batch starts after.
    after: Option<PropertyPostingCursor>,
    /// Where its postings start in [`IndexPage::hits`].
    first: usize,
    /// Its postings before that, which an earlier page read.
    dropped: usize,
}

/// The postings one page runs over, and how its cursor is made from where the shard ended.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct IndexPage {
    hits: Vec<PostingHit>,
    batches: Vec<Batch>,
    /// Where the walk goes on after the last batch; `None` when the walk ended.
    tail: Option<PropertyPostingCursor>,
    shard_resume: Option<PagePosition>,
}

impl IndexPage {
    /// Adds the batch the index returned after `after`, from `resume` when it is the page's first;
    /// where to read the next batch when the page wants one.
    fn push(
        &mut self,
        after: Option<PropertyPostingCursor>,
        batch: PostingHitPage,
        resume: Option<BatchResume>,
    ) -> Option<PropertyPostingCursor> {
        let mut hits = batch.hits;
        let mut dropped = 0;
        if let Some(resume) = resume {
            // The page goes on at the posting it ended on; when that vertex left the index since,
            // at the posting that now stands in its place.
            let found = hits
                .iter()
                .position(|hit| hit_vertex(*hit) == resume.at().anchor());
            dropped = found.unwrap_or_else(|| {
                usize::try_from(resume.hits_before())
                    .unwrap_or(usize::MAX)
                    .min(hits.len())
            });
            if found.is_some() {
                self.shard_resume = Some(resume.at());
            }
            hits.drain(..dropped);
        }
        self.batches.push(Batch {
            after,
            first: self.hits.len(),
            dropped,
        });
        self.hits.extend(hits);
        let next = batch.next.filter(|_| !batch.done)?;
        if self.hits.len() >= REFILL_BELOW || self.batches.len() >= MAX_BATCHES {
            self.tail = Some(next);
            return None;
        }
        Some(next)
    }

    /// The page's postings, in index key order.
    pub(crate) fn hits(&self) -> &[PostingHit] {
        &self.hits
    }

    /// Where the shard resumes on the page's first posting: the rows of it an earlier page took.
    pub(crate) const fn shard_resume(&self) -> Option<PagePosition> {
        self.shard_resume
    }

    /// The next page's cursor, from where the shard ended this one (`None` when it ran out of
    /// postings first); `None` when the walk is over.
    ///
    /// # Errors
    ///
    /// [`RouterError::Internal`] when the shard ended on a vertex the page did not send.
    pub(crate) fn next(
        &self,
        ended: Option<PagePosition>,
    ) -> Result<Option<IndexPagePosition>, RouterError> {
        let Some(ended) = ended else {
            return Ok(self
                .tail
                .as_ref()
                .map(|tail| IndexPagePosition::new(Some(index_posting(tail)), None)));
        };
        let position = self
            .hits
            .iter()
            .rposition(|hit| hit_vertex(*hit) == ended.anchor())
            .ok_or_else(|| {
                RouterError::Internal("a paged read ended on a vertex it was not sent".into())
            })?;
        let batch = self
            .batches
            .iter()
            .rev()
            .find(|batch| batch.first <= position)
            .ok_or_else(|| RouterError::Internal("a paged read has no batch".into()))?;
        let hits_before = position
            .saturating_sub(batch.first)
            .saturating_add(batch.dropped);
        Ok(Some(IndexPagePosition::new(
            batch.after.as_ref().map(index_posting),
            Some(BatchResume::new(
                u32::try_from(hits_before).unwrap_or(u32::MAX),
                ended,
            )),
        )))
    }
}

fn hit_vertex(hit: PostingHit) -> GlobalVertexId {
    GlobalVertexId::new(hit.shard_id, LocalVertexId::new(hit.vertex_id))
}

fn index_posting(cursor: &PropertyPostingCursor) -> IndexPosting {
    IndexPosting::new(
        cursor.value.clone(),
        GlobalVertexId::new(cursor.shard_id, LocalVertexId::new(cursor.vertex_id)),
    )
}

fn posting_cursor(posting: &IndexPosting) -> PropertyPostingCursor {
    PropertyPostingCursor {
        value: posting.value().to_vec(),
        shard_id: posting.vertex().shard_id,
        vertex_id: posting.vertex().local_vertex_id.raw(),
    }
}

#[cfg(test)]
mod tests {
    use gleaph_graph_kernel::federation::{ElementIdEncodingKey, ShardId};

    use super::*;

    const SHARD: ShardId = ShardId::new(0);

    /// An index walk over `(value, vertex)` postings in key order, as the index pages it.
    fn index_batch(
        postings: &[(u8, u32)],
        after: Option<&PropertyPostingCursor>,
        limit: usize,
    ) -> PostingHitPage {
        let start = after.map_or(0, |after| {
            let key = (
                after.value.first().copied().unwrap_or_default(),
                after.vertex_id,
            );
            postings.partition_point(|posting| *posting <= key)
        });
        let rest = postings.get(start..).unwrap_or_default();
        let taken = rest.get(..limit.min(rest.len())).unwrap_or_default();
        PostingHitPage {
            hits: taken
                .iter()
                .map(|&(_, vertex_id)| PostingHit {
                    shard_id: SHARD,
                    vertex_id,
                })
                .collect(),
            next: taken
                .last()
                .map(|&(value, vertex_id)| PropertyPostingCursor {
                    value: vec![value],
                    shard_id: SHARD,
                    vertex_id,
                }),
            done: taken.len() == rest.len(),
        }
    }

    fn read(postings: &[(u8, u32)], start: Option<&IndexPagePosition>) -> IndexPage {
        let mut after = start
            .and_then(IndexPagePosition::batch_after)
            .map(posting_cursor);
        let mut resume = start.and_then(IndexPagePosition::resume);
        let mut page = IndexPage::default();
        loop {
            let batch = index_batch(postings, after.as_ref(), BATCH_HITS as usize);
            match page.push(after, batch, resume.take()) {
                Some(next) => after = Some(next),
                None => return page,
            }
        }
    }

    /// What a shard does with a page: each vertex yields `rows_per_vertex` rows, the page takes
    /// `limit` of them from where it resumes, and it says where it ended when it filled up.
    fn run_shard(
        page: &IndexPage,
        rows_per_vertex: u32,
        limit: usize,
        out: &mut Vec<(u32, u32)>,
    ) -> Option<PagePosition> {
        let mut taken = 0;
        for (i, hit) in page.hits().iter().enumerate() {
            let skip = page
                .shard_resume()
                .filter(|resume| i == 0 && resume.anchor() == hit_vertex(*hit))
                .map_or(0, PagePosition::rows);
            for row in skip..rows_per_vertex {
                out.push((hit.vertex_id, row));
                taken += 1;
                if taken == limit {
                    return Some(PagePosition::new(hit_vertex(*hit), row + 1));
                }
            }
        }
        None
    }

    /// Reads every page, the walk changed by `between` before each page after the first.
    fn read_all(
        postings: &mut Vec<(u8, u32)>,
        rows_per_vertex: u32,
        limit: usize,
        mut between: impl FnMut(&mut Vec<(u8, u32)>, &[(u32, u32)]),
    ) -> Vec<(u32, u32)> {
        let key = ElementIdEncodingKey::host_test_fixture();
        let mut out = Vec::new();
        let mut cursor: Option<Vec<u8>> = None;
        for _ in 0..10_000 {
            let start = cursor
                .as_deref()
                .map(|bytes| IndexPagePosition::decode(bytes, &key).expect("cursor"));
            let page = read(postings, start.as_ref());
            let ended = run_shard(&page, rows_per_vertex, limit, &mut out);
            let Some(next) = page.next(ended).expect("next") else {
                return out;
            };
            cursor = Some(next.encode(&key));
            between(postings, &out);
        }
        panic!("the walk did not end");
    }

    fn postings(count: u32) -> Vec<(u8, u32)> {
        // Values repeat and do not follow vertex order, as an index's do.
        let mut postings: Vec<_> = (0..count)
            .map(|vertex| (u8::try_from(vertex * 7 % 13).unwrap_or(0), vertex))
            .collect();
        postings.sort_unstable();
        postings
    }

    fn every_row(postings: &[(u8, u32)], rows_per_vertex: u32) -> Vec<(u32, u32)> {
        postings
            .iter()
            .flat_map(|&(_, vertex)| (0..rows_per_vertex).map(move |row| (vertex, row)))
            .collect()
    }

    #[test]
    fn pages_return_every_row_once_in_index_order() {
        for (count, rows_per_vertex, limit) in [
            (1000, 1, 64),
            (1000, 3, 10),
            (300, 1, 1000),
            (600, 2, 255),
            (0, 1, 8),
            (257, 1, 256),
        ] {
            let mut walk = postings(count);
            let expected = every_row(&walk, rows_per_vertex);
            assert_eq!(
                read_all(&mut walk, rows_per_vertex, limit, |_, _| {}),
                expected,
                "{count} vertices, {rows_per_vertex} rows each, LIMIT {limit}"
            );
        }
    }

    #[test]
    fn a_page_goes_on_after_its_last_vertex_left_the_index() {
        let mut walk = postings(1000);
        let expected = every_row(&walk, 1);
        let mut removed = Vec::new();
        let out = read_all(&mut walk, 1, 64, |walk, out| {
            // The vertex the page ended on leaves the index before the next page.
            if let Some(&(last, _)) = out.last() {
                walk.retain(|&(_, vertex)| vertex != last);
                removed.push(last);
            }
        });
        // Rows already returned stay returned; none repeats and none after them is skipped.
        assert_eq!(out, expected);
        assert!(!removed.is_empty());
    }

    #[test]
    fn a_page_reads_another_batch_when_it_resumes_late_in_one() {
        let walk = postings(1000);
        let first = read(&walk, None);
        assert_eq!(first.hits().len(), BATCH_HITS as usize);
        let last = first.hits().last().copied().expect("hit");
        let next = first
            .next(Some(PagePosition::new(hit_vertex(last), 1)))
            .expect("next")
            .expect("cursor");
        let second = read(&walk, Some(&next));
        assert_eq!(second.hits().first(), Some(&last));
        assert!(second.hits().len() > REFILL_BELOW);
    }
}
