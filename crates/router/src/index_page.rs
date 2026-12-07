//! Paged reads whose leading pattern an index answers (ADR 0158).
//!
//! The Router reads the index's postings in batches, in index key order, and seeds the shard with
//! them; the shard runs the page over the seeds and says where it ended. The cursor names the
//! walk (an `IN` list walks each value in turn), the posting the page's first batch starts after
//! and the place in that batch where the page ended, so the next page reads the batch again from
//! the index and goes on from that place.

use gleaph_graph_kernel::federation::{GlobalVertexId, LocalVertexId};
use gleaph_graph_kernel::index::{
    IndexEqualSpec, PostingHit, PostingHitPage, PostingRangeRequest, PropertyPostingCursor,
};
use gleaph_graph_kernel::page::{BatchResume, IndexPagePosition, IndexPosting, PagePosition};

use crate::index_lookup::{IndexLookup, PropertyPageRequest, PropertyWalk};
use crate::seed::{IndexAnchor, SeedAnchorSet, SeedProbe};
use crate::state::RouterError;

/// Postings read from the index per call.
const BATCH_HITS: u32 = 256;

/// A page reads further batches while it holds fewer postings than this, so a page that ended
/// late in its batch still finds a page's worth of postings after that place.
const REFILL_BELOW: usize = 128;

/// Index calls one page may make, for a label or an `AND` that leaves out most of a walk's
/// postings, or an `IN` list of values with few postings each.
const MAX_BATCHES: usize = 8;

/// The property index walks a paged read follows in turn, with the label it also asks for: one
/// walk for an equality, a range, a prefix or an `AND` of them, one per value for an `IN` list,
/// and those of each arm in turn for an `OR` (an index union).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IndexPageWalk {
    walks: Vec<ArmWalk>,
    vertex_label_id: Option<u32>,
}

/// One walk, and the index union arm it answers (`0` without a union).
#[derive(Clone, Debug, PartialEq, Eq)]
struct ArmWalk {
    arm: u32,
    walk: PropertyWalk,
}

fn not_pageable(reason: &str) -> RouterError {
    RouterError::NotImplemented(format!("this query cannot be paged: {reason}"))
}

fn equal_spec(probe: &SeedProbe) -> IndexEqualSpec {
    IndexEqualSpec::vertex(
        probe.physical_index_id,
        probe.property_id,
        probe.payload_bytes.clone(),
    )
}

/// The encoded range `[low, high)` of one property an index anchor asks for.
struct RangeBound {
    physical_index_id: gleaph_graph_kernel::index::PhysicalIndexId,
    property_id: u32,
    low: Vec<u8>,
    high: Vec<u8>,
}

impl IndexPageWalk {
    /// The walks that answer `set`; `None` when no posting can match.
    ///
    /// # Errors
    ///
    /// [`RouterError::NotImplemented`] for a leading pattern that is not one variable answered by
    /// equalities, at most one range or prefix, or one `IN` list alone, with at most one label.
    pub(crate) fn from_seed_set(set: &SeedAnchorSet) -> Result<Option<Self>, RouterError> {
        let [variable] = set.variables.as_slice() else {
            return Err(not_pageable(
                "a paged index read anchors one variable on its property indexes",
            ));
        };
        let mut vertex_label_id = None;
        let mut conditions = Vec::new();
        let mut union = None;
        for anchor in &variable.anchors {
            match anchor {
                IndexAnchor::Label {
                    vertex_label_id: label,
                    ..
                } if vertex_label_id.is_none() => vertex_label_id = Some(*label),
                IndexAnchor::Union { arms, .. } if union.is_none() => union = Some(arms),
                other => conditions.push(other),
            }
        }
        // A union is the leading scan; the other conditions stay residual filters, so its arms
        // alone decide which vertices the walks read. Each arm's walks come after the previous
        // arm's, and a later arm's page skips what an earlier arm covers.
        let walks = match union {
            Some(arms) => {
                let mut walks = Vec::new();
                for (arm, anchor) in (0_u32..).zip(arms) {
                    if let Some(arm_walks) = walks_for(&[anchor])? {
                        walks.extend(arm_walks.into_iter().map(|walk| ArmWalk { arm, walk }));
                    }
                }
                if walks.is_empty() {
                    return Ok(None);
                }
                walks
            }
            None => match walks_for(&conditions)? {
                Some(walks) => walks
                    .into_iter()
                    .map(|walk| ArmWalk { arm: 0, walk })
                    .collect(),
                None => return Ok(None),
            },
        };
        Ok(Some(Self {
            walks,
            vertex_label_id,
        }))
    }

    /// The postings of the page that starts at `start` (the first walk's start when `None`).
    ///
    /// # Errors
    ///
    /// What the index returns.
    pub(crate) async fn read<I: IndexLookup + ?Sized>(
        &self,
        index: &I,
        start: Option<&IndexPagePosition>,
    ) -> Result<IndexPage, String> {
        self.read_with(async |req| index.lookup_property_page(req).await, start)
            .await
    }

    fn walk_at(&self, walk: u32) -> Option<&ArmWalk> {
        usize::try_from(walk)
            .ok()
            .and_then(|walk| self.walks.get(walk))
    }

    /// [`Self::read`] with each batch read by `fetch`.
    async fn read_with(
        &self,
        mut fetch: impl AsyncFnMut(PropertyPageRequest) -> Result<PostingHitPage, String>,
        start: Option<&IndexPagePosition>,
    ) -> Result<IndexPage, String> {
        let mut walk = start.map_or(0, IndexPagePosition::walk);
        let mut after = start
            .and_then(IndexPagePosition::batch_after)
            .map(posting_cursor);
        let mut resume = start.and_then(IndexPagePosition::resume);
        let mut page = IndexPage::default();
        while let Some(current) = self.walk_at(walk) {
            if page.hits.is_empty() {
                page.union_arms_read = current.arm;
            }
            let batch = fetch(PropertyPageRequest {
                walk: current.walk.clone(),
                vertex_label_id: self.vertex_label_id,
                after: after.clone(),
                limit: BATCH_HITS,
            })
            .await?;
            match page.push(walk, after, batch, resume.take()) {
                Read::Batch(next) => after = Some(next),
                Read::Stop => return Ok(page),
                Read::WalkEnd => {
                    walk = walk.saturating_add(1);
                    after = None;
                    let Some(next) = self.walk_at(walk) else {
                        return Ok(page);
                    };
                    // A page's postings come from one union arm: the shard skips the vertices
                    // the arms before it cover.
                    let next_arm = next.arm != current.arm && !page.hits.is_empty();
                    if page.is_full() || next_arm {
                        page.tail = Some(Tail { walk, after: None });
                        return Ok(page);
                    }
                }
            }
        }
        Ok(page)
    }
}

/// The walks that answer `anchors`, the conditions of one leading scan (or one union arm);
/// `None` when no posting can match.
fn walks_for(anchors: &[&IndexAnchor]) -> Result<Option<Vec<PropertyWalk>>, RouterError> {
    let mut equal_specs = Vec::new();
    let mut range: Option<RangeBound> = None;
    let mut union: Option<&[SeedProbe]> = None;
    for anchor in anchors {
        match anchor {
            IndexAnchor::Equal(probe) => equal_specs.push(equal_spec(probe)),
            IndexAnchor::Intersection { specs, .. } => {
                equal_specs.extend(specs.iter().cloned());
            }
            IndexAnchor::EqualUnion { probes, .. } if union.is_none() => union = Some(probes),
            IndexAnchor::Range(probe) if range.is_none() => {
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
                range = Some(RangeBound {
                    physical_index_id: probe.physical_index_id,
                    property_id: probe.property_id,
                    low,
                    high,
                });
            }
            IndexAnchor::Prefix(probe) if range.is_none() => {
                let (low, high) =
                    leaph_gql::value_index_key::text_prefix_range_bounds_for_encoded_key(
                        &probe.pattern_bytes,
                    )
                    .map_err(|e| {
                        RouterError::InvalidArgument(format!(
                            "prefix seed probe pattern is not supported: {e}"
                        ))
                    })?;
                range = Some(RangeBound {
                    physical_index_id: probe.physical_index_id,
                    property_id: probe.property_id,
                    low,
                    high,
                });
            }
            _ => {
                return Err(not_pageable(
                    "a paged index read follows equalities, one range or prefix, one IN list or an OR of them on vertex property indexes, and at most one label",
                ));
            }
        }
    }
    let walks = match (union, range, equal_specs.len()) {
        (Some(probes), None, 0) => {
            // The values in key order, each once: one value's postings are a walk of their
            // own, and a vertex has one value, so the walks do not overlap.
            let mut values: Vec<&SeedProbe> = probes.iter().collect();
            values.sort_by(|a, b| a.payload_bytes.cmp(&b.payload_bytes));
            values.dedup_by(|a, b| a.payload_bytes == b.payload_bytes);
            if values.is_empty() {
                return Ok(None);
            }
            values
                .into_iter()
                .map(|probe| PropertyWalk::Equal {
                    physical_index_id: probe.physical_index_id,
                    property_id: probe.property_id,
                    value: probe.payload_bytes.clone(),
                })
                .collect()
        }
        (Some(_), ..) => {
            return Err(not_pageable(
                "a paged index read takes an IN list on its own, not with other indexed conditions",
            ));
        }
        (None, Some(range), 0) => vec![PropertyWalk::Range {
            physical_index_id: range.physical_index_id,
            property_id: range.property_id,
            range: PostingRangeRequest::Between {
                low: range.low,
                high: range.high,
            },
        }],
        (None, Some(range), _) => vec![PropertyWalk::RangeIntersection {
            physical_index_id: range.physical_index_id,
            property_id: range.property_id,
            low: range.low,
            high: range.high,
            equal_specs,
        }],
        (None, None, 0) => {
            return Err(not_pageable(
                "a paged index read follows a vertex property index",
            ));
        }
        (None, None, 1) => {
            let spec = equal_specs.swap_remove(0);
            vec![PropertyWalk::Equal {
                physical_index_id: spec.physical_index_id,
                property_id: spec.property_id,
                value: spec.value,
            }]
        }
        (None, None, _) => vec![PropertyWalk::Intersection(equal_specs)],
    };
    Ok(Some(walks))
}

/// What a page reads after a batch.
enum Read {
    /// The batch after this posting of the same walk.
    Batch(PropertyPostingCursor),
    /// The next walk's first batch, if there is a next walk.
    WalkEnd,
    /// Nothing: the page has enough postings.
    Stop,
}

/// One batch of postings a page read.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Batch {
    walk: u32,
    /// The posting the batch starts after.
    after: Option<PropertyPostingCursor>,
    /// Where its postings start in [`IndexPage::hits`].
    first: usize,
    /// Its postings before that, which an earlier page read.
    dropped: usize,
}

/// Where the walks go on after a page's last batch.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Tail {
    walk: u32,
    after: Option<PropertyPostingCursor>,
}

/// The postings one page runs over, and how its cursor is made from where the shard ended.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct IndexPage {
    hits: Vec<PostingHit>,
    batches: Vec<Batch>,
    /// Where the walks go on after the last batch; `None` when they ended.
    tail: Option<Tail>,
    shard_resume: Option<PagePosition>,
    /// The index union arms whose walks came before the page's postings (`0` without a union).
    union_arms_read: u32,
}

impl IndexPage {
    fn is_full(&self) -> bool {
        self.hits.len() >= REFILL_BELOW || self.batches.len() >= MAX_BATCHES
    }

    /// Adds the batch walk `walk` returned after `after`, from `resume` when it is the page's
    /// first; what the page reads next.
    fn push(
        &mut self,
        walk: u32,
        after: Option<PropertyPostingCursor>,
        batch: PostingHitPage,
        resume: Option<BatchResume>,
    ) -> Read {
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
            walk,
            after,
            first: self.hits.len(),
            dropped,
        });
        self.hits.extend(hits);
        let Some(next) = batch.next.filter(|_| !batch.done) else {
            return Read::WalkEnd;
        };
        if self.is_full() {
            self.tail = Some(Tail {
                walk,
                after: Some(next),
            });
            return Read::Stop;
        }
        Read::Batch(next)
    }

    /// The page's postings, in walk and index key order.
    pub(crate) fn hits(&self) -> &[PostingHit] {
        &self.hits
    }

    /// The index union arms whose walks came before the page's postings: the shard skips the
    /// vertices they cover.
    pub(crate) const fn union_arms_read(&self) -> u32 {
        self.union_arms_read
    }

    /// Where the shard resumes on the page's first posting: the rows of it an earlier page took.
    pub(crate) const fn shard_resume(&self) -> Option<PagePosition> {
        self.shard_resume
    }

    /// The next page's cursor, from where the shard ended this one (`None` when it ran out of
    /// postings first); `None` when the walks are over.
    ///
    /// # Errors
    ///
    /// [`RouterError::Internal`] when the shard ended on a vertex the page did not send.
    pub(crate) fn next(
        &self,
        ended: Option<PagePosition>,
    ) -> Result<Option<IndexPagePosition>, RouterError> {
        let Some(ended) = ended else {
            return Ok(self.tail.as_ref().map(|tail| {
                IndexPagePosition::new(tail.walk, tail.after.as_ref().map(index_posting), None)
            }));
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
            batch.walk,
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
    use gleaph_graph_kernel::index::PhysicalIndexId;

    use super::*;

    const SHARD: ShardId = ShardId::new(0);

    /// Index walks over `(value, vertex)` postings in key order, one per `Equal` walk value.
    type Walks = Vec<Vec<(u8, u32)>>;

    /// A walk's postings after `after`, as the index pages them.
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

    /// One `Equal` walk per model walk, the walk's index as its value, walk `i` answering union
    /// arm `arms[i]`.
    fn walk_of_arms(walks: &Walks, arms: &[u32]) -> IndexPageWalk {
        IndexPageWalk {
            walks: (0..walks.len())
                .zip(arms)
                .map(|(walk, &arm)| ArmWalk {
                    arm,
                    walk: PropertyWalk::Equal {
                        physical_index_id: PhysicalIndexId::new(1).expect("index id"),
                        property_id: 0,
                        value: vec![u8::try_from(walk).expect("walk")],
                    },
                })
                .collect(),
            vertex_label_id: None,
        }
    }

    fn read(walks: &Walks, start: Option<&IndexPagePosition>) -> IndexPage {
        read_arms(walks, &vec![0; walks.len()], start)
    }

    fn read_arms(walks: &Walks, arms: &[u32], start: Option<&IndexPagePosition>) -> IndexPage {
        pollster::block_on(walk_of_arms(walks, arms).read_with(
            async |req| {
                let PropertyWalk::Equal { value, .. } = req.walk else {
                    panic!("model walks are equalities");
                };
                let walk = walks
                    .get(usize::from(value.first().copied().unwrap_or_default()))
                    .expect("walk");
                Ok(index_batch(
                    walk,
                    req.after.as_ref(),
                    usize::try_from(req.limit).expect("limit"),
                ))
            },
            start,
        ))
        .expect("read")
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

    /// Reads every page, the walks changed by `between` before each page after the first.
    fn read_all(
        walks: &mut Walks,
        rows_per_vertex: u32,
        limit: usize,
        mut between: impl FnMut(&mut Walks, &[(u32, u32)]),
    ) -> Vec<(u32, u32)> {
        let key = ElementIdEncodingKey::host_test_fixture();
        let mut out = Vec::new();
        let mut cursor: Option<Vec<u8>> = None;
        for _ in 0..10_000 {
            let start = cursor
                .as_deref()
                .map(|bytes| IndexPagePosition::decode(bytes, &key).expect("cursor"));
            let page = read(walks, start.as_ref());
            let ended = run_shard(&page, rows_per_vertex, limit, &mut out);
            let Some(next) = page.next(ended).expect("next") else {
                return out;
            };
            cursor = Some(next.encode(&key));
            between(walks, &out);
        }
        panic!("the walk did not end");
    }

    /// `count` vertices in one walk whose values repeat and do not follow vertex order, as an
    /// index's do.
    fn one_walk(count: u32) -> Walks {
        let mut postings: Vec<_> = (0..count)
            .map(|vertex| (u8::try_from(vertex * 7 % 13).unwrap_or(0), vertex))
            .collect();
        postings.sort_unstable();
        vec![postings]
    }

    /// The same vertices as an `IN` list: one walk per value.
    fn walk_per_value(count: u32) -> Walks {
        let mut walks: Walks = vec![Vec::new(); 13];
        for (value, vertex) in one_walk(count).concat() {
            if let Some(walk) = walks.get_mut(usize::from(value)) {
                walk.push((value, vertex));
            }
        }
        walks
    }

    fn every_row(walks: &Walks, rows_per_vertex: u32) -> Vec<(u32, u32)> {
        walks
            .concat()
            .iter()
            .flat_map(|&(_, vertex)| (0..rows_per_vertex).map(move |row| (vertex, row)))
            .collect()
    }

    const SHAPES: [(u32, u32, usize); 7] = [
        (1000, 1, 64),
        (1000, 3, 10),
        (300, 1, 1000),
        (600, 2, 255),
        (0, 1, 8),
        (257, 1, 256),
        (40, 1, 3),
    ];

    #[test]
    fn pages_return_every_row_once_in_index_order() {
        for make in [one_walk, walk_per_value] {
            for (count, rows_per_vertex, limit) in SHAPES {
                let mut walks = make(count);
                let expected = every_row(&walks, rows_per_vertex);
                assert_eq!(
                    read_all(&mut walks, rows_per_vertex, limit, |_, _| {}),
                    expected,
                    "{} walks, {count} vertices, {rows_per_vertex} rows each, LIMIT {limit}",
                    walks.len()
                );
            }
        }
    }

    #[test]
    fn a_page_goes_on_after_its_last_vertex_left_the_index() {
        for make in [one_walk, walk_per_value] {
            let mut walks = make(1000);
            let expected = every_row(&walks, 1);
            let mut removed = 0;
            let out = read_all(&mut walks, 1, 64, |walks, out| {
                // The vertex the page ended on leaves the index before the next page.
                if let Some(&(last, _)) = out.last() {
                    for walk in walks.iter_mut() {
                        walk.retain(|&(_, vertex)| vertex != last);
                    }
                    removed += 1;
                }
            });
            // Rows already returned stay returned; none repeats and none after them is skipped.
            assert_eq!(out, expected);
            assert!(removed > 0);
        }
    }

    #[test]
    fn a_page_reads_another_batch_when_it_resumes_late_in_one() {
        let walks = one_walk(1000);
        let first = read(&walks, None);
        assert_eq!(first.hits().len(), BATCH_HITS as usize);
        let last = first.hits().last().copied().expect("hit");
        let next = first
            .next(Some(PagePosition::new(hit_vertex(last), 1)))
            .expect("next")
            .expect("cursor");
        let second = read(&walks, Some(&next));
        assert_eq!(second.hits().first(), Some(&last));
        assert!(second.hits().len() > REFILL_BELOW);
    }

    #[test]
    fn a_page_reads_on_into_the_next_walks_and_stops_at_the_last() {
        // Small IN values: one page reads several walks, up to its batch budget, and the cursor
        // names the walk it ended in.
        let walks = walk_per_value(130);
        let page = read(&walks, None);
        let read_walks: usize = MAX_BATCHES;
        assert_eq!(
            page.hits().len(),
            walks.iter().take(read_walks).map(Vec::len).sum::<usize>()
        );
        assert_eq!(
            page.next(None).expect("next"),
            Some(IndexPagePosition::new(
                u32::try_from(read_walks).expect("walk"),
                None,
                None
            ))
        );
        let rest = read(&walks, page.next(None).expect("next").as_ref());
        assert_eq!(page.hits().len() + rest.hits().len(), 130);
        assert_eq!(rest.next(None).expect("next"), None);
        let ended = page.hits().get(20).copied().expect("hit");
        let next = page
            .next(Some(PagePosition::new(hit_vertex(ended), 1)))
            .expect("next")
            .expect("cursor");
        let in_walk = walks
            .iter()
            .position(|walk| walk.iter().any(|&(_, vertex)| vertex == ended.vertex_id))
            .expect("walk");
        assert_eq!(next.walk(), u32::try_from(in_walk).expect("walk"));
    }

    fn key(value: i64) -> Vec<u8> {
        leaph_gql::value_index_key::value_to_index_key_bytes(&leaph_gql::Value::Int64(value))
            .expect("encode")
            .expect("key")
    }

    fn probe(property_id: u32, value: i64) -> SeedProbe {
        SeedProbe {
            variable: "d".into(),
            property: format!("p{property_id}"),
            property_id,
            physical_index_id: PhysicalIndexId::new(u64::from(property_id) + 1).expect("id"),
            payload_bytes: key(value),
        }
    }

    fn range(property_id: u32, value: i64) -> IndexAnchor {
        IndexAnchor::Range(crate::seed::RangeSeedProbe {
            variable: "d".into(),
            property: format!("p{property_id}"),
            property_id,
            physical_index_id: PhysicalIndexId::new(u64::from(property_id) + 1).expect("id"),
            bound_bytes: key(value),
            bound: crate::seed::SeedRangeBound::Ge,
        })
    }

    fn property_walks(walk: &IndexPageWalk) -> Vec<&PropertyWalk> {
        walk.walks.iter().map(|walk| &walk.walk).collect()
    }

    fn walks_for(anchors: Vec<IndexAnchor>) -> Result<Option<IndexPageWalk>, RouterError> {
        IndexPageWalk::from_seed_set(&SeedAnchorSet {
            variables: vec![crate::seed::VariableAnchor {
                variable: "d".into(),
                anchors,
            }],
        })
    }

    #[test]
    fn anchors_become_the_walks_their_conditions_ask_for() {
        let label = IndexAnchor::Label {
            variable: "d".into(),
            vertex_label_id: 7,
        };
        let walk = walks_for(vec![
            IndexAnchor::EqualUnion {
                variable: "d".into(),
                probes: vec![probe(1, 9), probe(1, 1), probe(1, 9), probe(1, 5)],
            },
            label.clone(),
        ])
        .expect("walks")
        .expect("some");
        assert_eq!(walk.vertex_label_id, Some(7));
        // One walk per IN value, in key order, each once.
        let values: Vec<_> = property_walks(&walk)
            .into_iter()
            .map(|walk| match walk {
                PropertyWalk::Equal { value, .. } => value.clone(),
                other => panic!("{other:?}"),
            })
            .collect();
        assert_eq!(values, vec![key(1), key(5), key(9)]);

        let walk = walks_for(vec![
            IndexAnchor::Equal(probe(1, 3)),
            IndexAnchor::Equal(probe(2, 4)),
        ])
        .expect("walks")
        .expect("some");
        assert!(
            matches!(property_walks(&walk).as_slice(), [PropertyWalk::Intersection(specs)] if specs.len() == 2)
        );

        let walk = walks_for(vec![range(1, 4), IndexAnchor::Equal(probe(2, 4))])
            .expect("walks")
            .expect("some");
        assert!(matches!(
            property_walks(&walk).as_slice(),
            [PropertyWalk::RangeIntersection { property_id: 1, equal_specs, .. }] if equal_specs.len() == 1
        ));

        let walk = walks_for(vec![range(1, 4)]).expect("walks").expect("some");
        assert!(matches!(
            property_walks(&walk).as_slice(),
            [PropertyWalk::Range { property_id: 1, .. }]
        ));
    }

    #[test]
    fn anchors_without_one_ordered_walk_are_refused() {
        for anchors in [
            vec![
                IndexAnchor::EqualUnion {
                    variable: "d".into(),
                    probes: vec![probe(1, 1)],
                },
                IndexAnchor::Equal(probe(2, 4)),
            ],
            vec![range(1, 4), range(2, 4)],
            vec![IndexAnchor::LabelIntersection {
                variable: "d".into(),
                vertex_label_ids: vec![1, 2],
            }],
        ] {
            assert!(
                matches!(
                    walks_for(anchors.clone()),
                    Err(RouterError::NotImplemented(_))
                ),
                "{anchors:?}"
            );
        }
    }

    #[test]
    fn union_pages_hold_one_arm_and_skip_what_earlier_arms_read() {
        // Arm 0 walks two IN values, arm 1 one range walk; vertices 150..300 match both arms.
        let arm0 = walk_per_value(300);
        let mut walks: Walks = arm0.clone();
        let mut arms = vec![0; walks.len()];
        let arm1: Vec<(u8, u32)> = (150..450).map(|vertex| (0, vertex)).collect();
        walks.push(arm1);
        arms.push(1);
        let covered_by_arm0: std::collections::BTreeSet<u32> =
            arm0.concat().iter().map(|&(_, vertex)| vertex).collect();
        let key = ElementIdEncodingKey::host_test_fixture();
        for limit in [1, 7, 64, 1000] {
            let mut out = Vec::new();
            let mut cursor: Option<Vec<u8>> = None;
            let mut pages = 0;
            loop {
                pages += 1;
                assert!(pages < 10_000, "the walk did not end");
                let start = cursor
                    .as_deref()
                    .map(|bytes| IndexPagePosition::decode(bytes, &key).expect("cursor"));
                let page = read_arms(&walks, &arms, start.as_ref());
                let arms_of_page: std::collections::BTreeSet<u32> = page
                    .batches
                    .iter()
                    .filter_map(|batch| {
                        usize::try_from(batch.walk)
                            .ok()
                            .and_then(|walk| arms.get(walk))
                            .copied()
                    })
                    .collect();
                assert!(
                    arms_of_page.len() <= 1,
                    "a page mixes arms: {arms_of_page:?}"
                );
                // The shard skips what the arms before the page's arm cover.
                let mut kept = page.clone();
                if page.union_arms_read() > 0 {
                    kept.hits
                        .retain(|hit| !covered_by_arm0.contains(&hit.vertex_id));
                }
                let ended = run_shard(&kept, 1, limit, &mut out);
                let Some(next) = page.next(ended).expect("next") else {
                    break;
                };
                cursor = Some(next.encode(&key));
            }
            let vertices: Vec<u32> = out.iter().map(|&(vertex, _)| vertex).collect();
            let unique: std::collections::BTreeSet<u32> = vertices.iter().copied().collect();
            assert_eq!(
                vertices.len(),
                unique.len(),
                "LIMIT {limit}: a vertex repeats"
            );
            assert_eq!(unique, (0..450).collect(), "LIMIT {limit}");
        }
    }

    #[test]
    fn a_union_walks_each_arm_in_turn() {
        let walk = walks_for(vec![
            IndexAnchor::Union {
                variable: "d".into(),
                arms: vec![
                    IndexAnchor::EqualUnion {
                        variable: "d".into(),
                        probes: vec![probe(1, 5), probe(1, 2)],
                    },
                    range(2, 4),
                ],
            },
            IndexAnchor::Label {
                variable: "d".into(),
                vertex_label_id: 7,
            },
            // A conjunct beside the union stays a residual filter.
            IndexAnchor::Equal(probe(3, 1)),
        ])
        .expect("walks")
        .expect("some");
        assert_eq!(walk.vertex_label_id, Some(7));
        let arms: Vec<u32> = walk.walks.iter().map(|walk| walk.arm).collect();
        assert_eq!(arms, vec![0, 0, 1]);
        assert!(matches!(
            property_walks(&walk).as_slice(),
            [
                PropertyWalk::Equal { property_id: 1, .. },
                PropertyWalk::Equal { property_id: 1, .. },
                PropertyWalk::Range { property_id: 2, .. }
            ]
        ));
    }
}
