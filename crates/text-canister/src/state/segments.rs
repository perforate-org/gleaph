//! The searchable index as immutable `concorde-segment` images in stable memory, with the
//! deletions made since each image was written.
//!
//! ## Data ownership
//!
//! | Region | Content |
//! |---|---|
//! | 1 | `BTreeMap<SegmentId, SegmentRow>`: each live segment's pages, byte length, documents and deleted documents |
//! | 7 | `BTreeMap<(SegmentId, u32), DeletedBits>`: deleted docids of a segment, 64 Ki docids per container |
//! | 20 | raw 64 KiB pages holding the images; a page belongs to exactly one segment or to the free list |
//! | 21 | stable vector of free page numbers |
//!
//! The heap keeps every segment opened ([`Segment`] over a [`PagedImage`]): its term and key
//! indexes and norms. It is derived from regions 1 and 20 at open and kept in step by
//! [`SegmentIndex::seal`] and [`SegmentIndex::merge_step`], the only writers of region 1.
//!
//! ## Invariants
//!
//! - **One live copy per key.** Sealing deletes the live copy of every key in the batch before
//!   writing the batch's upserts, so a key is live in at most one segment; a merge keeps that.
//! - **Images never change.** A segment's pages are written once; deleting a document sets its
//!   bit in region 7, and a merge writes a new image and frees the inputs' pages.
//! - **Statistics include deleted documents.** BM25 sums document counts, lengths and document
//!   frequencies over the segments as written; deleted documents leave them when a merge drops
//!   them, so no counter changes on each write (the shared format's rule, `concorde-segment`).
//!
//! ## Merge policy
//!
//! Segments fall in size tiers by live documents (powers of [`MERGE_FANOUT`]). When a tier holds
//! [`MERGE_FANOUT`] segments, the smallest [`MERGE_FANOUT`] of the lowest such tier merge into
//! one; otherwise a segment whose deleted documents exceed a quarter is rewritten alone. A merge
//! runs within one message, so its inputs are capped at [`MAX_MERGE_INPUT_BYTES`]; larger merges
//! wait for a resumable merge.

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::BTreeMap as HeapMap;
use std::ops::RangeInclusive;

use concorde_rank::{Bm25Params, CollectionStats};
use concorde_segment::{
    Analyzer, Deletions, Document, FieldId, FieldSpec, FieldStats, Schema, Segment, SegmentWriter,
    Source, View, merge, search,
};
use ic_stable_structures::storable::{Bound, Storable};
use ic_stable_structures::vec::Vec as StableVec;
use ic_stable_structures::{BTreeMap, Memory};
use serde::{Deserialize, Serialize};

/// The one field of every image: the analyzed text.
const BODY: FieldId = FieldId::new(0);
/// Bytes of one image page, the stable-memory page size.
const PAGE_BYTES: usize = 65_536;
/// Docids per deletion container.
const DELETION_BITS: u32 = 65_536;
/// Bytes of one deletion container.
const DELETION_BYTES: usize = 8_192;
/// Segments of one size tier that merge together.
pub(crate) const MERGE_FANOUT: usize = 8;
/// Largest total input of one merge, in image bytes: a merge runs within one message.
pub(crate) const MAX_MERGE_INPUT_BYTES: u64 = 16 * 1024 * 1024;

/// A segment's number: increasing in the order segments are written.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct SegmentId(u64);

impl SegmentId {
    const MIN: Self = Self(0);

    fn next(self) -> Self {
        Self(self.0.checked_add(1).expect("segment ids are exhausted"))
    }
}

impl Storable for SegmentId {
    const BOUND: Bound = Bound::Bounded {
        max_size: 8,
        is_fixed_size: true,
    };

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(self.0.to_be_bytes().to_vec())
    }

    fn into_bytes(self) -> Vec<u8> {
        self.0.to_be_bytes().to_vec()
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        Self(u64::from_be_bytes(
            bytes.as_ref().try_into().expect("segment ids are 8 bytes"),
        ))
    }
}

/// A live segment: where its image is and how many of its documents are deleted.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
struct SegmentRow {
    /// The image's pages, in order.
    pages: Vec<u32>,
    /// The image's length in bytes.
    len: u64,
    /// Documents in the image, deleted or not.
    docs: u32,
    /// Documents deleted since the image was written.
    deleted: u32,
}

gleaph_graph_kernel::bincode_storable!(SegmentRow, "SegmentRow");

impl SegmentRow {
    fn live(&self) -> u32 {
        self.docs - self.deleted
    }

    /// Whether more than a quarter of the documents are deleted.
    fn mostly_stale(&self) -> bool {
        u64::from(self.deleted) * 4 > u64::from(self.docs)
    }
}

/// A segment image in stable-memory pages, read a range at a time.
#[derive(Clone)]
pub(crate) struct PagedImage<M> {
    memory: M,
    pages: Vec<u32>,
    len: usize,
}

impl<M> std::fmt::Debug for PagedImage<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PagedImage")
            .field("pages", &self.pages)
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

impl<M: Memory> Source for PagedImage<M> {
    fn size(&self) -> usize {
        self.len
    }

    /// Copies the range into a fresh buffer, page by page, without zeroing it first: a query
    /// reads whole posting lists, and filling them with zeros before the copy doubles the writes.
    fn read(&self, offset: usize, len: usize) -> Cow<'_, [u8]> {
        let mut out: Vec<u8> = Vec::with_capacity(len);
        let mut done = 0;
        while done < len {
            let at = offset + done;
            let within = at % PAGE_BYTES;
            let n = (PAGE_BYTES - within).min(len - done);
            // `Segment` reads only within the image, whose pages cover its length.
            let page = self.pages[at / PAGE_BYTES];
            // SAFETY: `out` has capacity `len` and `done + n <= len`, so the destination is
            // `n` writable bytes of `out`'s own allocation, which cannot overlap stable memory.
            // `read_unsafe` initializes all `n` of them before returning.
            unsafe {
                self.memory.read_unsafe(
                    page_offset(page) + within as u64,
                    out.as_mut_ptr().add(done),
                    n,
                );
            }
            done += n;
        }
        // SAFETY: the loop initialized every byte in `0..len`.
        unsafe { out.set_len(len) };
        Cow::Owned(out)
    }
}

fn page_offset(page: u32) -> u64 {
    u64::from(page) * PAGE_BYTES as u64
}

/// The image pages (region 20) and the free ones (region 21).
struct Pages<M: Memory> {
    memory: M,
    free: StableVec<u32, M>,
}

impl<M: Memory + Clone> Pages<M> {
    /// Writes `image` to pages, reusing free ones first, and returns them in order.
    fn write(&mut self, image: &[u8]) -> Vec<u32> {
        image
            .chunks(PAGE_BYTES)
            .map(|chunk| {
                let page = self.allocate();
                self.memory.write(page_offset(page), chunk);
                page
            })
            .collect()
    }

    fn allocate(&mut self) -> u32 {
        if let Some(page) = self.free.pop() {
            return page;
        }
        let page = self.memory.size();
        assert!(
            self.memory.grow(1) >= 0,
            "stable memory cannot hold another segment page"
        );
        u32::try_from(page).expect("segment page numbers fit u32")
    }

    fn release(&mut self, pages: &[u32]) {
        for page in pages {
            self.free.push(page);
        }
    }

    fn image(&self, row: &SegmentRow) -> PagedImage<M> {
        PagedImage {
            memory: self.memory.clone(),
            pages: row.pages.clone(),
            len: usize::try_from(row.len).expect("images fit the address space"),
        }
    }

    #[cfg(test)]
    fn free_count(&self) -> u64 {
        self.free.len()
    }
}

/// Deleted docids of one segment, for 64 Ki consecutive docids (container `docid >> 16`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DeletedBits([u8; DELETION_BYTES]);

impl Default for DeletedBits {
    fn default() -> Self {
        Self([0; DELETION_BYTES])
    }
}

impl DeletedBits {
    fn locate(docid: u32) -> (usize, u8) {
        let bit = (docid % DELETION_BITS) as usize;
        (bit / 8, 1 << (bit % 8))
    }

    fn contains(&self, docid: u32) -> bool {
        let (byte, mask) = Self::locate(docid);
        self.0[byte] & mask != 0
    }

    /// The first bit from `docid`'s on that is `set`, as a bit of the container; `None` when
    /// there is none.
    fn next_with(&self, docid: u32, set: bool) -> Option<u32> {
        let (start, mask) = Self::locate(docid);
        let wanted = |byte: u8| if set { byte } else { !byte };
        // The first byte without the bits before `docid`'s.
        let first = wanted(self.0[start]) & !(mask - 1);
        if first != 0 {
            return Some(start as u32 * 8 + first.trailing_zeros());
        }
        let at = self.0[start + 1..]
            .iter()
            .position(|&byte| wanted(byte) != 0)?
            + start
            + 1;
        Some(at as u32 * 8 + wanted(self.0[at]).trailing_zeros())
    }

    /// Sets `docid`'s bit; false when it was already set.
    fn insert(&mut self, docid: u32) -> bool {
        let (byte, mask) = Self::locate(docid);
        let fresh = self.0[byte] & mask == 0;
        self.0[byte] |= mask;
        fresh
    }
}

impl Storable for DeletedBits {
    const BOUND: Bound = Bound::Bounded {
        max_size: DELETION_BYTES as u32,
        is_fixed_size: true,
    };

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Borrowed(&self.0)
    }

    fn into_bytes(self) -> Vec<u8> {
        self.0.to_vec()
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        Self(
            bytes
                .as_ref()
                .try_into()
                .expect("deletion containers are 8 KiB"),
        )
    }
}

type DeletedMap<M> = BTreeMap<(SegmentId, u32), DeletedBits, M>;

/// One segment's deletions as a query reads them: a container at a time, the last one kept.
struct SegmentDeletions<'a, M: Memory> {
    map: &'a DeletedMap<M>,
    segment: SegmentId,
    /// Whether the segment has any deletion: most postings of a query are checked against none.
    any: bool,
    last: RefCell<Option<(u32, Option<DeletedBits>)>>,
}

impl<'a, M: Memory> SegmentDeletions<'a, M> {
    fn new(map: &'a DeletedMap<M>, segment: SegmentId) -> Self {
        let any = map
            .range((segment, 0)..=(segment, u32::MAX))
            .next()
            .is_some();
        Self {
            map,
            segment,
            any,
            last: RefCell::new(None),
        }
    }
}

impl<M: Memory> SegmentDeletions<'_, M> {
    /// Runs `read` over the container holding `docid`, `None` when it has no deletion.
    fn with_container<T>(&self, docid: u32, read: impl FnOnce(Option<&DeletedBits>) -> T) -> T {
        let container = docid / DELETION_BITS;
        let mut last = self.last.borrow_mut();
        if last.as_ref().is_none_or(|(at, _)| *at != container) {
            *last = Some((container, self.map.get(&(self.segment, container))));
        }
        read(last.as_ref().and_then(|(_, bits)| bits.as_ref()))
    }
}

impl<M: Memory> Deletions for SegmentDeletions<'_, M> {
    fn live_run(&self, docid: u32) -> Option<RangeInclusive<u32>> {
        if !self.any {
            return Some(docid..=u32::MAX);
        }
        let mut at = docid;
        loop {
            let base = at - at % DELETION_BITS;
            let last = base + (DELETION_BITS - 1);
            // The run within the container, ending at its end at the latest.
            let run = self.with_container(at, |bits| match bits {
                None => Some((at - base, last - base)),
                Some(bits) => {
                    let start = bits.next_with(at, false)?;
                    let end = bits
                        .next_with(base + start, true)
                        .map_or(DELETION_BITS - 1, |deleted| deleted - 1);
                    Some((start, end))
                }
            });
            match run {
                Some((start, end)) => return Some(base + start..=base + end),
                // Every docid left in the container is deleted: on to the next one.
                None => at = last.checked_add(1)?,
            }
        }
    }

    fn is_deleted(&self, docid: u32) -> bool {
        self.any && self.with_container(docid, |bits| bits.is_some_and(|bits| bits.contains(docid)))
    }
}

/// A segment's deletions, with every docid outside `allowed` (ascending) hidden too.
struct Only<'a, M: Memory> {
    deleted: SegmentDeletions<'a, M>,
    allowed: Vec<u32>,
}

impl<M: Memory> Deletions for Only<'_, M> {
    /// Readers jump from candidate to candidate.
    fn live_run(&self, docid: u32) -> Option<RangeInclusive<u32>> {
        let mut at = docid;
        loop {
            let candidate = *self
                .allowed
                .get(self.allowed.partition_point(|&allowed| allowed < at))?;
            let run = self.deleted.live_run(candidate)?;
            if *run.start() == candidate {
                return Some(candidate..=candidate);
            }
            at = *run.start();
        }
    }

    fn is_deleted(&self, docid: u32) -> bool {
        self.allowed.binary_search(&docid).is_err() || self.deleted.is_deleted(docid)
    }
}

/// What one merge did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Merged {
    /// Segments merged into one.
    pub(crate) inputs: u64,
    /// Deleted documents the merge dropped.
    pub(crate) dropped: u64,
}

/// Totals over every segment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct IndexTotals {
    /// Documents in the images, deleted or not.
    pub(crate) docs: u64,
    /// Deleted documents not yet dropped by a merge.
    pub(crate) deleted: u64,
    /// Analyzed units of every document in the images, deleted or not.
    pub(crate) units: u64,
    pub(crate) segments: u64,
}

/// A hit: the document's key and its BM25 score (16.16 fixed point).
pub(crate) type KeyScore = (u64, u32);

/// The segments of the index and their deletions.
pub(crate) struct SegmentIndex<M: Memory> {
    rows: BTreeMap<SegmentId, SegmentRow, M>,
    deleted: DeletedMap<M>,
    pages: Pages<M>,
    schema: Schema,
    opened: HeapMap<SegmentId, Segment<PagedImage<M>>>,
}

/// The memories of a [`SegmentIndex`]: regions 1, 7, 20 and 21.
#[cfg_attr(test, derive(Clone))]
pub(crate) struct SegmentMemories<M> {
    pub(super) rows: M,
    pub(super) deleted: M,
    pub(super) pages: M,
    pub(super) free_pages: M,
}

impl<M: Memory + Clone> SegmentIndex<M> {
    /// Opens the index over `memories`; every image is written by `analyzer`'s pipeline.
    pub(crate) fn init(memories: SegmentMemories<M>, analyzer: Analyzer) -> Self {
        let schema = Schema::new([FieldSpec::new(BODY, analyzer)]).expect("one field");
        let mut index = Self {
            rows: BTreeMap::init(memories.rows),
            deleted: BTreeMap::init(memories.deleted),
            pages: Pages {
                memory: memories.pages,
                free: StableVec::init(memories.free_pages),
            },
            schema,
            opened: HeapMap::new(),
        };
        let rows: Vec<(SegmentId, SegmentRow)> = index
            .rows
            .iter()
            .map(|entry| (*entry.key(), entry.value()))
            .collect();
        for (id, row) in rows {
            let segment = index.open(&row);
            index.opened.insert(id, segment);
        }
        index
    }

    fn open(&self, row: &SegmentRow) -> Segment<PagedImage<M>> {
        let segment = Segment::open(self.pages.image(row)).expect("stored segment images open");
        assert!(
            segment.schema() == self.schema,
            "a stored segment was written by another analyzer"
        );
        segment
    }

    /// Applies a batch of changes by key (`None` deletes): the live copy of every key leaves the
    /// index, then the upserts become one new segment. Returns the documents written.
    pub(crate) fn seal(&mut self, batch: HeapMap<u64, Option<Vec<String>>>) -> u64 {
        for &key in batch.keys() {
            self.delete(key);
        }
        let mut writer = SegmentWriter::new(self.schema.clone());
        let mut written = 0u64;
        for (key, units) in batch {
            let Some(units) = units else {
                continue;
            };
            let mut document = Document::new(key.to_be_bytes().to_vec());
            document.add(BODY, &units);
            writer.add(document).expect("keys of a batch are distinct");
            written += 1;
        }
        if written > 0 {
            let image = writer.finish().expect("an analyzed batch encodes");
            self.insert(&image);
        }
        written
    }

    /// Deletes the live copy of `key`, if any segment has one.
    fn delete(&mut self, key: u64) {
        let bytes = key.to_be_bytes();
        let found = self.opened.iter().rev().find_map(|(&id, segment)| {
            let docid = segment.docid(&bytes).expect("stored key blocks decode")?;
            (!SegmentDeletions::new(&self.deleted, id).is_deleted(docid)).then_some((id, docid))
        });
        if let Some((id, docid)) = found {
            self.mark(id, docid);
        }
    }

    fn mark(&mut self, id: SegmentId, docid: u32) {
        let container = (id, docid / DELETION_BITS);
        let mut bits = self.deleted.get(&container).unwrap_or_default();
        if !bits.insert(docid) {
            return;
        }
        self.deleted.insert(container, bits);
        let mut row = self
            .rows
            .get(&id)
            .expect("a deleted docid's segment is live");
        row.deleted += 1;
        self.rows.insert(id, row);
    }

    /// Writes `image` as a new segment.
    fn insert(&mut self, image: &[u8]) {
        let id = self
            .rows
            .last_key_value()
            .map_or(SegmentId::MIN, |(last, _)| last.next());
        let row = SegmentRow {
            pages: self.pages.write(image),
            len: image.len() as u64,
            docs: 0,
            deleted: 0,
        };
        let segment = self.open(&row);
        let row = SegmentRow {
            docs: segment.doc_count(),
            ..row
        };
        self.rows.insert(id, row);
        self.opened.insert(id, segment);
    }

    /// The `k` live documents that score best for `terms` with BM25, best first (score
    /// descending, then key ascending). With `candidates` (ascending), only those keys rank.
    pub(crate) fn search(
        &self,
        terms: &[String],
        k: usize,
        candidates: Option<&[u64]>,
    ) -> Vec<KeyScore> {
        let deletions: Vec<Box<dyn Deletions + '_>> = self
            .opened
            .iter()
            .map(|(&id, segment)| -> Box<dyn Deletions + '_> {
                let deleted = SegmentDeletions::new(&self.deleted, id);
                match candidates {
                    None => Box::new(deleted),
                    Some(keys) => Box::new(Only {
                        deleted,
                        allowed: docids_of(segment, keys),
                    }),
                }
            })
            .collect();
        let views: Vec<View<'_, PagedImage<M>>> = self
            .opened
            .values()
            .zip(&deletions)
            .map(|(segment, deleted)| View::new(segment, deleted.as_ref()))
            .collect();
        let terms: Vec<&[u8]> = terms.iter().map(String::as_bytes).collect();
        search(&views, BODY, &terms, Bm25Params::default(), k)
            .expect("stored segments decode")
            .into_iter()
            .map(|found| (key_of(found.key()), found.score()))
            .collect()
    }

    /// Runs the merge the policy picks, if any (module docs, "Merge policy").
    pub(crate) fn merge_step(&mut self) -> Option<Merged> {
        let inputs = self.plan_merge()?;
        let image = {
            let deletions: Vec<SegmentDeletions<'_, M>> = inputs
                .iter()
                .map(|&id| SegmentDeletions::new(&self.deleted, id))
                .collect();
            let views: Vec<View<'_, PagedImage<M>>> = inputs
                .iter()
                .zip(&deletions)
                .map(|(id, deleted)| View::new(&self.opened[id], deleted as &dyn Deletions))
                .collect();
            merge(&views).expect("stored segments merge")
        };
        let mut dropped = 0u64;
        for id in &inputs {
            let row = self.rows.remove(id).expect("merge inputs are live");
            dropped += u64::from(row.deleted);
            let containers: Vec<(SegmentId, u32)> = self
                .deleted
                .range((*id, 0)..=(*id, u32::MAX))
                .map(|entry| *entry.key())
                .collect();
            for container in containers {
                self.deleted.remove(&container);
            }
            self.pages.release(&row.pages);
            self.opened.remove(id);
        }
        let merged = Segment::open(image.as_slice()).expect("a merged image opens");
        if merged.doc_count() > 0 {
            self.insert(&image);
        }
        Some(Merged {
            inputs: inputs.len() as u64,
            dropped,
        })
    }

    /// The segments the next merge takes, oldest first, or `None` when nothing needs merging.
    fn plan_merge(&self) -> Option<Vec<SegmentId>> {
        let rows: Vec<(SegmentId, SegmentRow)> = self
            .rows
            .iter()
            .map(|entry| (*entry.key(), entry.value()))
            .collect();
        let fits = |ids: &[(SegmentId, SegmentRow)]| {
            ids.iter().map(|(_, row)| row.len).sum::<u64>() <= MAX_MERGE_INPUT_BYTES
        };
        let mut tiers: HeapMap<u32, Vec<(SegmentId, SegmentRow)>> = HeapMap::new();
        for (id, row) in &rows {
            tiers
                .entry(tier(row.live()))
                .or_default()
                .push((*id, row.clone()));
        }
        for members in tiers.values_mut() {
            if members.len() < MERGE_FANOUT {
                continue;
            }
            members.sort_by_key(|(id, row)| (row.live(), *id));
            members.truncate(MERGE_FANOUT);
            if fits(members) {
                let mut ids: Vec<SegmentId> = members.iter().map(|(id, _)| *id).collect();
                ids.sort();
                return Some(ids);
            }
        }
        rows.iter()
            .find(|(_, row)| row.mostly_stale() && row.len <= MAX_MERGE_INPUT_BYTES)
            .map(|(id, _)| vec![*id])
    }

    /// Totals over every segment.
    pub(crate) fn totals(&self) -> IndexTotals {
        let mut totals = IndexTotals::default();
        for entry in self.rows.iter() {
            let row = entry.value();
            totals.docs += u64::from(row.docs);
            totals.deleted += u64::from(row.deleted);
            totals.segments += 1;
        }
        totals.units = self.collection().total_len();
        totals
    }

    /// BM25's collection statistics over every segment, deleted documents included.
    pub(crate) fn collection(&self) -> CollectionStats {
        self.opened
            .values()
            .filter_map(|segment| segment.field(BODY))
            .map(FieldStats::collection)
            .fold(CollectionStats::default(), CollectionStats::merge)
    }

    /// The document frequency of `term` over every segment, deleted documents included.
    #[cfg(test)]
    pub(crate) fn df(&self, term: &str) -> u64 {
        self.opened
            .values()
            .filter_map(|segment| {
                segment
                    .term(BODY, term.as_bytes())
                    .expect("stored dictionaries decode")
            })
            .map(|postings| u64::from(postings.df()))
            .sum()
    }

    /// Exhaustive BM25 over every live posting of `terms`, without the ranking driver or impact
    /// tables: the oracle [`Self::search`] must equal. Same statistics, same tie-break.
    #[cfg(any(test, feature = "canbench"))]
    pub(crate) fn exhaustive(&self, terms: &[String], k: usize) -> Vec<KeyScore> {
        use concorde_index::Scorer as _;
        use concorde_rank::{Bm25, Impacts, Norms};
        let bm25 = Bm25::new(Bm25Params::default(), self.collection());
        let mut scores: HeapMap<u64, u32> = HeapMap::new();
        for term in terms {
            let df: u64 = self
                .opened
                .values()
                .filter_map(|segment| {
                    segment
                        .term(BODY, term.as_bytes())
                        .expect("stored dictionaries decode")
                })
                .map(|postings| u64::from(postings.df()))
                .sum();
            for (&id, segment) in &self.opened {
                let Some(postings) = segment
                    .term(BODY, term.as_bytes())
                    .expect("stored dictionaries decode")
                else {
                    continue;
                };
                let deleted = SegmentDeletions::new(&self.deleted, id);
                let scorer = bm25.term(
                    df,
                    Norms::new(segment.norms(BODY)),
                    Impacts::new(&[]).expect("an empty table"),
                );
                for posting in postings.postings().expect("stored lists decode") {
                    if deleted.is_deleted(posting.docid()) {
                        continue;
                    }
                    let key = segment
                        .key(posting.docid())
                        .expect("stored key blocks decode")
                        .expect("a posting's docid has a key");
                    let score = scores.entry(key_of(&key)).or_insert(0);
                    *score = score.saturating_add(scorer.score(posting));
                }
            }
        }
        let mut ranked: Vec<KeyScore> = scores.into_iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
        ranked.truncate(k);
        ranked
    }

    /// The keys of the first `limit` live documents holding `term`, segment by segment in id
    /// order and docid order within one: a posting walk without scoring.
    #[cfg(any(test, feature = "canbench"))]
    pub(crate) fn first_live_keys(&self, term: &str, limit: usize) -> Vec<u64> {
        let mut keys = Vec::new();
        for (&id, segment) in &self.opened {
            // A full window needs nothing from the remaining segments: skip their dictionary
            // and posting list reads.
            if keys.len() >= limit {
                break;
            }
            let Some(postings) = segment
                .term(BODY, term.as_bytes())
                .expect("stored dictionaries decode")
            else {
                continue;
            };
            let deleted = SegmentDeletions::new(&self.deleted, id);
            let mut reader = postings.reader().expect("stored lists open");
            let mut docids = Vec::new();
            // A block at a time, never more than the window still needs.
            let mut block = [concorde_index::Posting::new(0, 0); 128];
            while keys.len() + docids.len() < limit {
                let want = (limit - keys.len() - docids.len()).min(block.len());
                let read =
                    concorde_index::PostingReader::next_block(&mut reader, &mut block[..want])
                        .expect("stored lists decode");
                if read == 0 {
                    break;
                }
                docids.extend(
                    block[..read]
                        .iter()
                        .map(|posting| posting.docid())
                        .filter(|&docid| !deleted.is_deleted(docid)),
                );
            }
            let found = segment.keys_of(&docids).expect("stored key blocks decode");
            keys.extend(found.iter().map(|key| key_of(key)));
        }
        keys
    }

    /// Whether the merge policy has work.
    pub(crate) fn wants_merge(&self) -> bool {
        self.plan_merge().is_some()
    }

    #[cfg(test)]
    pub(crate) fn free_pages(&self) -> u64 {
        self.pages.free_count()
    }
}

/// The size tier of a segment with `live` documents: `log_FANOUT(live)`.
fn tier(live: u32) -> u32 {
    live.max(1).ilog(MERGE_FANOUT as u32)
}

/// The docids of `keys` (ascending) present in `segment`, ascending.
fn docids_of<S: Source>(segment: &Segment<S>, keys: &[u64]) -> Vec<u32> {
    let keys: Vec<[u8; 8]> = keys.iter().map(|key| key.to_be_bytes()).collect();
    segment
        .docids_of(&keys)
        .expect("stored key blocks decode")
        .into_iter()
        .flatten()
        .collect()
}

/// The `u64` a stored document key encodes.
fn key_of(bytes: &[u8]) -> u64 {
    u64::from_be_bytes(bytes.try_into().expect("document keys are 8 bytes"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ic_stable_structures::VectorMemory;

    fn index() -> SegmentIndex<VectorMemory> {
        SegmentIndex::init(
            SegmentMemories {
                rows: VectorMemory::default(),
                deleted: VectorMemory::default(),
                pages: VectorMemory::default(),
                free_pages: VectorMemory::default(),
            },
            Analyzer::new(1, 0),
        )
    }

    fn units(text: &str) -> Option<Vec<String>> {
        Some(text.split(' ').map(str::to_owned).collect())
    }

    #[test]
    fn paged_images_read_across_page_boundaries() {
        let memory = VectorMemory::default();
        let mut pages = Pages {
            memory: memory.clone(),
            free: StableVec::init(VectorMemory::default()),
        };
        let image: Vec<u8> = (0..PAGE_BYTES * 2 + 10).map(|n| (n % 251) as u8).collect();
        // A freed page is reused before the region grows.
        let first = pages.write(&[1, 2, 3]);
        pages.release(&first);
        let row = SegmentRow {
            pages: pages.write(&image),
            len: image.len() as u64,
            docs: 0,
            deleted: 0,
        };
        assert_eq!(row.pages, [0, 1, 2]);
        let paged = pages.image(&row);
        assert_eq!(paged.size(), image.len());
        let around = PAGE_BYTES - 3;
        assert_eq!(
            paged.read(around, PAGE_BYTES + 6).as_ref(),
            &image[around..around + PAGE_BYTES + 6]
        );
        assert_eq!(paged.read(0, image.len()).as_ref(), image.as_slice());
    }

    #[test]
    fn deletions_mark_once_and_read_through_the_last_container() {
        let mut bits = DeletedBits::default();
        assert!(bits.insert(70_000));
        assert!(!bits.insert(70_000));
        assert!(bits.contains(70_000) && !bits.contains(70_001));
        let mut index = index();
        let mut batch = HeapMap::new();
        for key in 0..5 {
            batch.insert(key, units("a b"));
        }
        assert_eq!(index.seal(batch), 5);
        index.delete(3);
        index.delete(3);
        let totals = index.totals();
        assert_eq!((totals.docs, totals.deleted, totals.units), (5, 1, 10));
    }

    #[test]
    fn deletions_answer_live_runs_across_containers() {
        let mut bits = DeletedBits::default();
        for docid in [0, 1, 2, 9, 70_000] {
            bits.insert(docid % DELETION_BITS);
        }
        assert_eq!(bits.next_with(0, false), Some(3));
        assert_eq!(bits.next_with(3, true), Some(9));
        assert_eq!(bits.next_with(10, true), Some(70_000 % DELETION_BITS));
        let mut full = DeletedBits([u8::MAX; DELETION_BYTES]);
        assert_eq!(full.next_with(5, false), None);
        full.0[DELETION_BYTES - 1] = 0x7F;
        assert_eq!(full.next_with(5, false), Some(DELETION_BITS - 1));

        let mut map: DeletedMap<VectorMemory> = BTreeMap::init(VectorMemory::default());
        let segment = SegmentId(1);
        // The first container: all deleted but docid 9; the second: none.
        let mut first = DeletedBits([u8::MAX; DELETION_BYTES]);
        first.0[1] = !0b10;
        map.insert((segment, 0), first);
        let deletions = SegmentDeletions::new(&map, segment);
        assert_eq!(deletions.live_run(0), Some(9..=9));
        assert_eq!(
            deletions.live_run(10),
            Some(DELETION_BITS..=2 * DELETION_BITS - 1)
        );
        assert!(deletions.is_deleted(8) && !deletions.is_deleted(9));
        let only = Only {
            deleted: SegmentDeletions::new(&map, segment),
            allowed: vec![4, 9, 70_000],
        };
        assert_eq!(only.live_run(0), Some(9..=9));
        assert_eq!(only.live_run(10), Some(70_000..=70_000));
        assert_eq!(only.live_run(70_001), None);
        assert!(only.is_deleted(4) && !only.is_deleted(9));
    }

    #[test]
    fn sealing_replaces_the_live_copy_of_each_key() {
        let mut index = index();
        index.seal(HeapMap::from([(1, units("old words")), (2, units("old"))]));
        index.seal(HeapMap::from([
            (1, units("new words")),
            (2, None),
            (3, None),
        ]));
        assert_eq!(index.search(&["old".to_owned()], 10, None), []);
        let hits = index.search(&["words".to_owned()], 10, None);
        assert_eq!(hits.iter().map(|hit| hit.0).collect::<Vec<_>>(), [1]);
        let totals = index.totals();
        assert_eq!((totals.segments, totals.docs, totals.deleted), (2, 3, 2));
    }

    #[test]
    fn tiers_merge_by_fanout_and_stale_segments_alone() {
        assert_eq!(
            (tier(0), tier(7), tier(8), tier(63), tier(64)),
            (0, 0, 1, 1, 2)
        );
        let mut index = index();
        for key in 0..MERGE_FANOUT as u64 - 1 {
            index.seal(HeapMap::from([(key, units("x y"))]));
        }
        assert!(!index.wants_merge());
        index.seal(HeapMap::from([(100, units("x"))]));
        let merged = index.merge_step().expect("a full tier merges");
        assert_eq!(
            merged,
            Merged {
                inputs: MERGE_FANOUT as u64,
                dropped: 0
            }
        );
        assert_eq!(index.totals().segments, 1);
        assert_eq!(
            index.free_pages(),
            MERGE_FANOUT as u64 - 1,
            "the merged image reuses a freed page"
        );
        // Deleting a quarter and more makes the lone segment stale: it is rewritten alone.
        for key in 0..3 {
            index.seal(HeapMap::from([(key, None)]));
        }
        assert!(index.wants_merge());
        assert_eq!(
            index.merge_step(),
            Some(Merged {
                inputs: 1,
                dropped: 3
            })
        );
        let totals = index.totals();
        assert_eq!((totals.docs, totals.deleted, totals.segments), (5, 0, 1));
        assert!(index.merge_step().is_none());
    }

    #[test]
    fn candidates_restrict_the_ranking() {
        let mut index = index();
        index.seal(HeapMap::from([
            (1, units("a")),
            (2, units("a a")),
            (3, units("b")),
        ]));
        index.seal(HeapMap::from([(4, units("a"))]));
        let all = index.search(&["a".to_owned()], 10, None);
        assert_eq!(all.len(), 3);
        let only = index.search(&["a".to_owned()], 10, Some(&[2, 3, 4, 9]));
        let keys: Vec<u64> = only.iter().map(|hit| hit.0).collect();
        assert_eq!(keys.len(), 2);
        assert!(keys.contains(&2) && keys.contains(&4));
    }
}
