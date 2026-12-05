//! The searchable index as immutable `concorde-segment` images in stable memory, with the
//! deletions made since each image was written.
//!
//! ## Data ownership
//!
//! | Region | Content |
//! |---|---|
//! | 1 | `BTreeMap<SegmentId, SegmentRow>`: each live segment's pages, byte length, documents and deleted documents |
//! | 7 | `BTreeMap<(SegmentId, u32), DeletedBits>`: deleted docids of a segment, 64 Ki docids per container |
//! | 20 | raw 64 KiB pages holding the images; a page belongs to exactly one segment, to the running merge's spool, or to the free list |
//! | 21 | stable vector of free page numbers |
//! | 22 | `Cell<Option<MergeRow>>`: the running merge's inputs and its saved `concorde_segment::Merge` state |
//! | 23 | `BTreeMap<(u32, u32), u32>`: the running merge's spool, (stream, page index) → page |
//! | 24 | `BTreeMap<(SegmentId, u32), ()>`: docids of merge inputs deleted after the merge started |
//!
//! The heap keeps every segment opened ([`Segment`] over a [`PagedImage`]): its term and key
//! indexes and norms. It is derived from regions 1 and 20 at open and kept in step by
//! [`SegmentIndex::seal`] and [`SegmentIndex::merge_step`], the only writers of region 1. The
//! running merge is taken up from region 22 at open.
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
//! one; otherwise a segment whose deleted documents exceed a quarter is rewritten alone.
//!
//! ## Resumable merges
//!
//! One merge runs at a time, over as many messages as it needs: each
//! [`SegmentIndex::merge_step`] goes on until its caller's budget says stop, writing the new
//! image and the merge's scratch to pages of region 20 (named in region 23) and saving the
//! merge's state in region 22, so an upgrade takes it up where it stopped. Its inputs stay live
//! and searchable until it is published.
//!
//! - **The merge sees deletions as they stood when it started.** A document of an input deleted
//!   later is marked in region 7 as usual, so searches hide it at once, and also recorded in
//!   region 24, which the merge's view subtracts. The merge is therefore a function of its
//!   inputs alone, the same however its steps fall.
//! - **Publishing carries the late deletions over.** The new image replaces its inputs, and each
//!   document in region 24 is deleted from it by key (a key is live in at most one segment).

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::BTreeMap as HeapMap;
use std::ops::RangeInclusive;

use concorde_rank::{Bm25Params, CollectionStats};
use concorde_segment::{
    Analyzer, Deletions, Document, FieldId, FieldSpec, FieldStats, Found, Merge, PhraseQuery,
    Positions, Progress, Schema, Segment, SegmentWriter, Source, Spool, SpoolError, Stream, View,
    WordQuery, search_phrase, search_words,
};
use gleaph_graph_kernel::provisioning::init_args::TextPositions;

use crate::analyzer::Analyzed;
use ic_stable_structures::storable::{Bound, Storable};
use ic_stable_structures::vec::Vec as StableVec;
use ic_stable_structures::{BTreeMap, Cell, Memory};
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

    /// Writes `bytes` at `within` of `page`.
    fn write_at(&self, page: u32, within: usize, bytes: &[u8]) {
        self.memory.write(page_offset(page) + within as u64, bytes);
    }

    /// Reads `out.len()` bytes at `within` of `page`.
    fn read_at(&self, page: u32, within: usize, out: &mut [u8]) {
        self.memory.read(page_offset(page) + within as u64, out);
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

/// Docids of merge inputs deleted after the merge started (region 24).
type LateMap<M> = BTreeMap<(SegmentId, u32), (), M>;

/// The running merge's spool pages (region 23): (stream, page index) → page.
type SpoolMap<M> = BTreeMap<(u32, u32), u32, M>;

/// An input's deletions as they stood when the merge started: region 7 without the deletions
/// recorded since in region 24.
struct AtMergeStart<'a, M: Memory> {
    deleted: SegmentDeletions<'a, M>,
    late: &'a LateMap<M>,
    segment: SegmentId,
}

impl<M: Memory> Deletions for AtMergeStart<'_, M> {
    /// A run of one: merges read deletions a docid at a time.
    fn live_run(&self, docid: u32) -> Option<RangeInclusive<u32>> {
        let live = self.deleted.live_run(docid).map(|run| *run.start());
        let late = self
            .late
            .range((self.segment, docid)..=(self.segment, u32::MAX))
            .next()
            .map(|entry| entry.key().1);
        let start = match (live, late) {
            (Some(live), Some(late)) => live.min(late),
            (one, other) => one.or(other)?,
        };
        Some(start..=start)
    }

    fn is_deleted(&self, docid: u32) -> bool {
        self.deleted.is_deleted(docid) && !self.late.contains_key(&(self.segment, docid))
    }
}

/// The running merge's streams, each a run of pages taken from the free list.
struct MergeSpool<'a, M: Memory> {
    pages: &'a mut Pages<M>,
    streams: &'a mut SpoolMap<M>,
}

/// The page holding byte `at` of a stream, and the byte's place in it.
fn page_of(at: u64) -> (u32, usize) {
    let index = u32::try_from(at / PAGE_BYTES as u64).expect("spool streams fit u32 pages");
    (index, (at % PAGE_BYTES as u64) as usize)
}

impl<M: Memory + Clone> Spool for MergeSpool<'_, M> {
    fn write(&mut self, stream: Stream, offset: u64, bytes: &[u8]) -> Result<(), SpoolError> {
        let mut done = 0;
        while done < bytes.len() {
            let (index, within) = page_of(offset + done as u64);
            let n = (PAGE_BYTES - within).min(bytes.len() - done);
            let page = if let Some(page) = self.streams.get(&(stream.get(), index)) {
                page
            } else {
                let page = self.pages.allocate();
                self.streams.insert((stream.get(), index), page);
                page
            };
            self.pages.write_at(page, within, &bytes[done..done + n]);
            done += n;
        }
        Ok(())
    }

    fn read(&self, stream: Stream, offset: u64, len: usize) -> Cow<'_, [u8]> {
        let mut out = vec![0; len];
        let mut done = 0;
        while done < len {
            let (index, within) = page_of(offset + done as u64);
            let n = (PAGE_BYTES - within).min(len - done);
            // The merge reads only bytes it wrote.
            let page = self
                .streams
                .get(&(stream.get(), index))
                .expect("a merge reads only what it wrote");
            self.pages.read_at(page, within, &mut out[done..done + n]);
            done += n;
        }
        Cow::Owned(out)
    }
}

/// The running merge as region 22 keeps it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
struct MergeRow {
    /// The inputs, oldest first.
    inputs: Vec<u64>,
    /// The merge's saved state ([`Merge::state`]).
    state: Vec<u8>,
}

gleaph_graph_kernel::bincode_storable!(MergeRow, "MergeRow");

/// The running merge in the heap.
struct Running {
    inputs: Vec<SegmentId>,
    job: Merge,
}

/// What one merge step did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MergeStep {
    /// The policy has nothing to merge.
    Idle,
    /// The merge stopped at the budget and goes on next step.
    Running,
    /// A merge ended and its image replaced its inputs.
    Published(Merged),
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
    merge_row: Cell<Option<MergeRow>, M>,
    spool: SpoolMap<M>,
    late: LateMap<M>,
    running: Option<Running>,
}

/// The memories of a [`SegmentIndex`]: regions 1, 7, 20, 21, 22, 23 and 24.
#[cfg_attr(test, derive(Clone))]
pub(crate) struct SegmentMemories<M> {
    pub(super) rows: M,
    pub(super) deleted: M,
    pub(super) pages: M,
    pub(super) free_pages: M,
    pub(super) merge: M,
    pub(super) spool: M,
    pub(super) late: M,
}

impl<M: Memory + Clone> SegmentIndex<M> {
    /// Opens the index over `memories`; every image is written by `analyzer`'s pipeline and
    /// keeps `positions` or not.
    pub(crate) fn init(
        memories: SegmentMemories<M>,
        analyzer: Analyzer,
        positions: TextPositions,
    ) -> Self {
        let positions = match positions {
            TextPositions::Kept => Positions::Kept,
            TextPositions::Omitted => Positions::Omitted,
        };
        let body = FieldSpec::new(BODY, analyzer).with_positions(positions);
        let schema = Schema::new([body]).expect("one field");
        let mut index = Self {
            rows: BTreeMap::init(memories.rows),
            deleted: BTreeMap::init(memories.deleted),
            pages: Pages {
                memory: memories.pages,
                free: StableVec::init(memories.free_pages),
            },
            schema,
            opened: HeapMap::new(),
            merge_row: Cell::init(memories.merge, None),
            spool: BTreeMap::init(memories.spool),
            late: BTreeMap::init(memories.late),
            running: None,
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
        index.running = index.merge_row.get().as_ref().map(|row| Running {
            inputs: row.inputs.iter().map(|&id| SegmentId(id)).collect(),
            job: Merge::from_state(&row.state).expect("a saved merge state decodes"),
        });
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
    pub(crate) fn seal(&mut self, batch: HeapMap<u64, Option<Analyzed>>) -> u64 {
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
            match units.positioned() {
                Some(positioned) => document.add_at(BODY, positioned),
                None => document.add(BODY, units.units()),
            }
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
        if self
            .running
            .as_ref()
            .is_some_and(|running| running.inputs.contains(&id))
        {
            self.late.insert((id, docid), ());
        }
        let mut row = self
            .rows
            .get(&id)
            .expect("a deleted docid's segment is live");
        row.deleted += 1;
        self.rows.insert(id, row);
    }

    /// Writes `image` as a new segment.
    fn insert(&mut self, image: &[u8]) {
        let pages = self.pages.write(image);
        self.insert_pages(pages, image.len() as u64);
    }

    /// Adds the image of `len` bytes in `pages` as a new segment, and returns its id.
    fn insert_pages(&mut self, pages: Vec<u32>, len: u64) -> SegmentId {
        let id = self
            .rows
            .last_key_value()
            .map_or(SegmentId::MIN, |(last, _)| last.next());
        let row = SegmentRow {
            pages,
            len,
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
        id
    }

    /// The `k` live documents that score best for `query` with BM25, best first (score
    /// descending, then key ascending). With `candidates` (ascending), only those keys rank.
    pub(crate) fn search(
        &self,
        query: &WordQuery,
        k: usize,
        candidates: Option<&[u64]>,
    ) -> Vec<KeyScore> {
        self.with_views(candidates, |views| {
            search_words(views, BODY, query, Bm25Params::default(), k)
                .expect("stored segments decode")
        })
    }

    /// The `k` live documents holding every phrase of `query` (each unit at its position),
    /// ranked with BM25 over its terms they hold, best first; with `candidates` (ascending),
    /// only those keys rank. `None` when the index keeps no positions.
    pub(crate) fn search_phrase(
        &self,
        query: &PhraseQuery,
        k: usize,
        candidates: Option<&[u64]>,
    ) -> Option<Vec<KeyScore>> {
        if self.schema.fields().first()?.positions() != Positions::Kept {
            return None;
        }
        Some(self.with_views(candidates, |views| {
            search_phrase(views, BODY, query, Bm25Params::default(), k)
                .expect("stored segments decode and keep positions")
        }))
    }

    /// Runs `rank` over a view of every segment that hides deleted documents and, with
    /// `candidates` (ascending), every document whose key is not among them.
    fn with_views(
        &self,
        candidates: Option<&[u64]>,
        rank: impl FnOnce(&[View<'_, PagedImage<M>>]) -> Vec<Found>,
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
        rank(&views)
            .into_iter()
            .map(|found| (key_of(found.key()), found.score()))
            .collect()
    }

    /// Goes on with the running merge, or starts the one the policy picks, until `go_on` says
    /// to stop or the merge is published (module docs, "Resumable merges").
    pub(crate) fn merge_step(&mut self, go_on: impl FnMut() -> bool) -> MergeStep {
        if self.running.is_none() {
            let Some(inputs) = self.plan_merge() else {
                return MergeStep::Idle;
            };
            let job = {
                let segments: Vec<&Segment<PagedImage<M>>> =
                    inputs.iter().map(|id| &self.opened[id]).collect();
                let none = concorde_segment::DeletedDocs::new();
                let views: Vec<View<'_, PagedImage<M>>> = segments
                    .iter()
                    .map(|segment| View::new(segment, &none))
                    .collect();
                Merge::new(&views).expect("live segments share the schema")
            };
            self.running = Some(Running { inputs, job });
        }
        let running = self.running.as_mut().expect("a merge is running");
        let progress = {
            let deletions: Vec<AtMergeStart<'_, M>> = running
                .inputs
                .iter()
                .map(|&id| AtMergeStart {
                    deleted: SegmentDeletions::new(&self.deleted, id),
                    late: &self.late,
                    segment: id,
                })
                .collect();
            let views: Vec<View<'_, PagedImage<M>>> = running
                .inputs
                .iter()
                .zip(&deletions)
                .map(|(id, deleted)| View::new(&self.opened[id], deleted as &dyn Deletions))
                .collect();
            let mut spool = MergeSpool {
                pages: &mut self.pages,
                streams: &mut self.spool,
            };
            running
                .job
                .step(&views, &mut spool, go_on)
                .expect("stored segments merge")
        };
        if let Progress::Done(len) = progress {
            MergeStep::Published(self.publish(len))
        } else {
            let row = MergeRow {
                inputs: running.inputs.iter().map(|id| id.0).collect(),
                state: running.job.state(),
            };
            self.merge_row.set(Some(row));
            MergeStep::Running
        }
    }

    /// Replaces the running merge's inputs with its image of `len` bytes, deletes from it what
    /// was deleted from them since the merge started, and frees its scratch.
    fn publish(&mut self, len: u64) -> Merged {
        let running = self.running.take().expect("a merge is running");
        // Late deletions by key, read while the inputs are still open.
        let late: Vec<(SegmentId, u32)> = self.late.iter().map(|entry| *entry.key()).collect();
        let late_keys: Vec<[u8; 8]> = late
            .iter()
            .map(|(id, docid)| {
                let key = self.opened[id]
                    .key(*docid)
                    .expect("stored key blocks decode")
                    .expect("a deleted docid has a key");
                key.as_ref().try_into().expect("document keys are 8 bytes")
            })
            .collect();
        for entry in late {
            self.late.remove(&entry);
        }
        let mut image = Vec::new();
        let mut scratch = Vec::new();
        let streams: Vec<((u32, u32), u32)> = self
            .spool
            .iter()
            .map(|entry| (*entry.key(), entry.value()))
            .collect();
        for ((stream, _), page) in streams.iter().copied() {
            if stream == Stream::IMAGE.get() {
                image.push(page);
            } else {
                scratch.push(page);
            }
        }
        for (key, _) in &streams {
            self.spool.remove(key);
        }
        self.pages.release(&scratch);
        let mut dropped = 0u64;
        for id in &running.inputs {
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
        self.merge_row.set(None);
        let image_row = SegmentRow {
            pages: image,
            len,
            docs: 0,
            deleted: 0,
        };
        let merged_docs = Segment::open(self.pages.image(&image_row))
            .expect("a merged image opens")
            .doc_count();
        if merged_docs > 0 {
            let id = self.insert_pages(image_row.pages, len);
            let segment = &self.opened[&id];
            let docids: Vec<u32> = segment
                .docids_of(&late_keys_sorted(late_keys))
                .expect("stored key blocks decode")
                .into_iter()
                .flatten()
                .collect();
            for docid in docids {
                self.mark(id, docid);
            }
        } else {
            self.pages.release(&image_row.pages);
        }
        Merged {
            inputs: running.inputs.len() as u64,
            dropped,
        }
    }

    /// The segments the next merge takes, oldest first, or `None` when nothing needs merging.
    fn plan_merge(&self) -> Option<Vec<SegmentId>> {
        let rows: Vec<(SegmentId, SegmentRow)> = self
            .rows
            .iter()
            .map(|entry| (*entry.key(), entry.value()))
            .collect();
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
            let mut ids: Vec<SegmentId> = members.iter().map(|(id, _)| *id).collect();
            ids.sort();
            return Some(ids);
        }
        rows.iter()
            .find(|(_, row)| row.mostly_stale())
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

    /// Whether a merge is running or the merge policy has work.
    pub(crate) fn wants_merge(&self) -> bool {
        self.running.is_some() || self.plan_merge().is_some()
    }

    #[cfg(test)]
    /// The bytes of every live segment image (measurement only).
    #[cfg(test)]
    pub(crate) fn image_bytes(&self) -> u64 {
        self.rows.iter().map(|entry| entry.value().len).sum()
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

/// `keys` in ascending order, as a key lookup takes them.
fn late_keys_sorted(mut keys: Vec<[u8; 8]>) -> Vec<[u8; 8]> {
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// The `u64` a stored document key encodes.
fn key_of(bytes: &[u8]) -> u64 {
    u64::from_be_bytes(bytes.try_into().expect("document keys are 8 bytes"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ic_stable_structures::VectorMemory;

    /// A query for `term` alone.
    fn exact(term: &str) -> WordQuery {
        WordQuery::new([concorde_segment::Word::Exact(term.as_bytes())])
    }

    fn memories() -> SegmentMemories<VectorMemory> {
        SegmentMemories {
            rows: VectorMemory::default(),
            deleted: VectorMemory::default(),
            pages: VectorMemory::default(),
            free_pages: VectorMemory::default(),
            merge: VectorMemory::default(),
            spool: VectorMemory::default(),
            late: VectorMemory::default(),
        }
    }

    fn index() -> SegmentIndex<VectorMemory> {
        SegmentIndex::init(
            memories(),
            crate::analyzer::Pipeline::of(1).segment_analyzer(),
            TextPositions::Omitted,
        )
    }

    /// A merge stopped after every piece of work, reopened as after an upgrade, with deletes and
    /// updates of its inputs' documents in between, publishes what the documents now say.
    #[test]
    fn merges_resume_across_reopens_and_carry_late_deletions() {
        let regions = memories();
        let mut index = SegmentIndex::init(
            regions.clone(),
            crate::analyzer::Pipeline::of(1).segment_analyzer(),
            TextPositions::Omitted,
        );
        let text = |key: u64| format!("w{} w{} all", key % 7, key % 13);
        let mut model: HeapMap<u64, String> = HeapMap::new();
        for segment in 0..MERGE_FANOUT as u64 {
            let batch: HeapMap<u64, Option<Analyzed>> = (0..300)
                .map(|n| {
                    let key = segment * 300 + n;
                    model.insert(key, text(key));
                    (key, units(&text(key)))
                })
                .collect();
            index.seal(batch);
        }
        assert_eq!(index.merge_step(|| false), MergeStep::Running);
        let mut steps = 1;
        let mut key = 0u64;
        loop {
            // Between steps: delete one input document, update another (its new copy goes to a
            // new segment), and now and then reopen.
            index.seal(HeapMap::from([(key, None), (key + 1, units("fresh all"))]));
            model.remove(&key);
            model.insert(key + 1, "fresh all".to_owned());
            key += 37;
            if steps % 5 == 0 {
                index = SegmentIndex::init(
                    regions.clone(),
                    crate::analyzer::Pipeline::of(1).segment_analyzer(),
                    TextPositions::Omitted,
                );
            }
            steps += 1;
            match index.merge_step(|| false) {
                MergeStep::Running => {}
                MergeStep::Published(merged) => {
                    assert_eq!(merged.inputs, MERGE_FANOUT as u64);
                    break;
                }
                MergeStep::Idle => panic!("the merge was running"),
            }
        }
        assert!(steps > 10, "{steps} steps");
        assert!(index.late.is_empty() && index.spool.is_empty());
        for word in ["all", "fresh", "w3", "w11"] {
            let mut found: Vec<u64> = index
                .search(&exact(word), usize::MAX >> 1, None)
                .into_iter()
                .map(|hit| hit.0)
                .collect();
            found.sort_unstable();
            let want: Vec<u64> = model
                .iter()
                .filter(|(_, text)| text.split(' ').any(|w| w == word))
                .map(|(&key, _)| key)
                .collect();
            assert_eq!(found, want, "{word}");
        }
        let totals = index.totals();
        assert_eq!(totals.docs - totals.deleted, model.len() as u64);
    }

    fn units(text: &str) -> Option<Analyzed> {
        Some(Analyzed::without_positions(
            text.split(' ').map(str::to_owned).collect(),
        ))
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
        assert_eq!(index.search(&exact("old"), 10, None), []);
        let hits = index.search(&exact("words"), 10, None);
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
        let merged = index.merge_step(|| true);
        assert_eq!(
            merged,
            MergeStep::Published(Merged {
                inputs: MERGE_FANOUT as u64,
                dropped: 0
            })
        );
        assert_eq!(index.totals().segments, 1);
        assert_eq!(
            index.free_pages() + 1,
            index.pages.memory.size(),
            "every page but the merged image's is free again, the merge's scratch too"
        );
        // Deleting a quarter and more makes the lone segment stale: it is rewritten alone.
        for key in 0..3 {
            index.seal(HeapMap::from([(key, None)]));
        }
        assert!(index.wants_merge());
        assert_eq!(
            index.merge_step(|| true),
            MergeStep::Published(Merged {
                inputs: 1,
                dropped: 3
            })
        );
        let totals = index.totals();
        assert_eq!((totals.docs, totals.deleted, totals.segments), (5, 0, 1));
        assert_eq!(index.merge_step(|| true), MergeStep::Idle);
    }

    fn positioned(text: &str) -> Option<Analyzed> {
        Some(
            crate::analyzer::Pipeline::of(crate::analyzer::ANALYZER_MULTILINGUAL)
                .analyze_positioned(text, TextPositions::Kept)
                .stored(),
        )
    }

    fn phrase_keys(index: &SegmentIndex<VectorMemory>, phrase: &str) -> Vec<u64> {
        let analyzed = crate::analyzer::Pipeline::of(crate::analyzer::ANALYZER_MULTILINGUAL)
            .analyze_positioned(phrase, TextPositions::Kept);
        let query = concorde_segment::Phrase::new(analyzed.surface()).into();
        let mut keys: Vec<u64> = index
            .search_phrase(&query, 1000, None)
            .expect("the index keeps positions")
            .into_iter()
            .map(|hit| hit.0)
            .collect();
        keys.sort_unstable();
        keys
    }

    /// Phrases match across sealed segments, through deletions and updates, and the same
    /// documents match once a merge (stopped and reopened between steps) has rewritten them.
    #[test]
    fn phrases_match_across_segments_and_resumed_merges() {
        let regions = memories();
        let open = || {
            SegmentIndex::init(
                regions.clone(),
                crate::analyzer::Pipeline::of(0).segment_analyzer(),
                TextPositions::Kept,
            )
        };
        let mut index = open();
        let text = |key: u64| match key % 4 {
            0 => format!("the quick brown fox w{}", key % 5),
            1 => format!("brown the quick fox w{}", key % 5),
            2 => format!("全文検索の位置 quick w{}", key % 5),
            _ => format!("位置の全文検索 brown w{}", key % 5),
        };
        let mut model: HeapMap<u64, String> = HeapMap::new();
        for segment in 0..MERGE_FANOUT as u64 {
            let batch: HeapMap<u64, Option<Analyzed>> = (0..40)
                .map(|n| {
                    let key = segment * 40 + n;
                    model.insert(key, text(key));
                    (key, positioned(&text(key)))
                })
                .collect();
            index.seal(batch);
        }
        index.seal(HeapMap::from([
            (0, None),
            (1, positioned("the quick brown fox")),
        ]));
        model.remove(&0);
        model.insert(1, "the quick brown fox".to_owned());
        let want = |model: &HeapMap<u64, String>, needle: &str| -> Vec<u64> {
            model
                .iter()
                .filter(|(_, text)| text.contains(needle))
                .map(|(&key, _)| key)
                .collect()
        };
        let check = |index: &SegmentIndex<VectorMemory>, model: &HeapMap<u64, String>| {
            for phrase in [
                "quick brown",
                "the quick",
                "全文検索",
                "検索の位置",
                "fox w3",
            ] {
                assert_eq!(phrase_keys(index, phrase), want(model, phrase), "{phrase}");
            }
        };
        check(&index, &model);
        assert_eq!(index.merge_step(|| false), MergeStep::Running);
        let mut steps = 0;
        loop {
            steps += 1;
            if steps % 3 == 0 {
                index = open();
            }
            match index.merge_step(|| false) {
                MergeStep::Running => {}
                MergeStep::Published(_) => break,
                MergeStep::Idle => panic!("the merge was running"),
            }
        }
        check(&index, &model);
    }

    #[test]
    fn phrases_need_an_index_with_positions() {
        let mut index = index();
        index.seal(HeapMap::from([(1, units("a b"))]));
        let query = concorde_segment::Phrase::consecutive(["a", "b"]).into();
        assert_eq!(index.search_phrase(&query, 10, None), None);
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
        let all = index.search(&exact("a"), 10, None);
        assert_eq!(all.len(), 3);
        let only = index.search(&exact("a"), 10, Some(&[2, 3, 4, 9]));
        let keys: Vec<u64> = only.iter().map(|hit| hit.0).collect();
        assert_eq!(keys.len(), 2);
        assert!(keys.contains(&2) && keys.contains(&4));
    }
}
