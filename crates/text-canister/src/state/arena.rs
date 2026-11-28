//! Dense variable-length byte store backing the swapped regions (plan 0295).
//!
//! `ic_stable_structures::vec::Vec` reserves a full `max_size` slot per element, so
//! variable-size blobs cannot live in a stable vector directly without capping their
//! length or wasting space on every slot. This module owns the one canonical dense
//! alternative: a fixed-size chunk arena ([`BlobArena`] over `Vec<BlobChunk>`) addressed
//! by [`BlobRef`] records `{chunk_start, chunk_count, byte_len}` that themselves live in
//! plain dense vectors indexed by `term_id` / deque slot.
//!
//! Allocation: a blob takes a run of a power-of-two number of chunks, its class, and keeps it
//! while it fits, so a rewrite that grows or shrinks within the class stays **in place** and a
//! list growing by appends moves only when it doubles. A run a blob leaves (outgrowing its
//! class, or dropped by its owner through [`BlobArena::free`]) joins its class's free list and
//! is handed to the next blob of that class before the arena grows: chunk 0 holds the 32 list
//! heads, and a free run keeps the next free run of its class in its first eight bytes.

use ic_stable_structures::Memory;
use ic_stable_structures::storable::{Bound as SBound, Storable};
use ic_stable_structures::vec::Vec as StableVec;
use std::borrow::Cow;

/// Bytes per arena chunk: the smallest run. Term strings, short posting lists and block-max
/// tables (most of a dictionary) fit one; longer blobs take power-of-two runs of them.
pub(crate) const ARENA_CHUNK_BYTES: usize = 256;

/// Size classes: class `k` holds runs of `2^k` chunks. One u64 free-list head per class fills
/// chunk 0 exactly.
const CLASSES: usize = ARENA_CHUNK_BYTES / 8;

/// A list head or link meaning "no run": chunk 0 is the header, so no run starts there.
const NO_RUN: u64 = 0;

/// One fixed-size arena chunk.
#[derive(Clone)]
pub(crate) struct BlobChunk([u8; ARENA_CHUNK_BYTES]);

impl Storable for BlobChunk {
    const BOUND: SBound = SBound::Bounded {
        max_size: ARENA_CHUNK_BYTES as u32,
        is_fixed_size: true,
    };

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Borrowed(&self.0)
    }

    fn into_bytes(self) -> Vec<u8> {
        self.0.to_vec()
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        assert_eq!(
            bytes.len(),
            ARENA_CHUNK_BYTES,
            "corrupt blob arena chunk length"
        );
        Self(bytes.as_ref().try_into().expect("checked length"))
    }
}

/// Locator for one byte string inside a [`BlobArena`]. Fixed-size record; `chunk_count 0`
/// encodes the empty blob regardless of the other fields.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct BlobRef {
    pub(crate) chunk_start: u64,
    pub(crate) chunk_count: u32,
    pub(crate) byte_len: u32,
}

impl BlobRef {
    /// The empty-blob locator.
    pub(crate) const EMPTY: Self = Self {
        chunk_start: 0,
        chunk_count: 0,
        byte_len: 0,
    };

    /// True when the ref addresses no bytes.
    pub(crate) fn is_empty(self) -> bool {
        self.chunk_count == 0
    }

    fn chunk_count_for(byte_len: usize) -> u32 {
        byte_len.div_ceil(ARENA_CHUNK_BYTES) as u32
    }
}

/// Fixed-size `Storable` carrier for [`BlobRef`] (16 bytes: u64 start + u32 count +
/// u32 len, little-endian). The raw bytes are shared with [`crate::state`] record packing.
#[derive(Clone, Copy)]
pub(crate) struct BlobRefSlot(pub(crate) [u8; 16]);

impl From<BlobRef> for BlobRefSlot {
    fn from(r: BlobRef) -> Self {
        let mut out = [0u8; 16];
        out[0..8].copy_from_slice(&r.chunk_start.to_le_bytes());
        out[8..12].copy_from_slice(&r.byte_len.to_le_bytes());
        out[12..16].copy_from_slice(&r.chunk_count.to_le_bytes());
        Self(out)
    }
}

impl From<BlobRefSlot> for BlobRef {
    fn from(slot: BlobRefSlot) -> Self {
        let b = &slot.0;
        Self {
            chunk_start: u64::from_le_bytes(b[0..8].try_into().expect("fixed width")),
            byte_len: u32::from_le_bytes(b[8..12].try_into().expect("fixed width")),
            chunk_count: u32::from_le_bytes(b[12..16].try_into().expect("fixed width")),
        }
    }
}

impl Storable for BlobRefSlot {
    const BOUND: SBound = SBound::Bounded {
        max_size: 16,
        is_fixed_size: true,
    };

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Borrowed(&self.0)
    }

    fn into_bytes(self) -> Vec<u8> {
        self.0.to_vec()
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        Self(bytes.as_ref().try_into().expect("corrupt blob ref width"))
    }
}

/// Where `StableVec` (ic-stable-structures 0.7) puts element 0: elements of a fixed-size type
/// follow its header back to back, one `max_size` slot each. Reads and in-place rewrites go to
/// the memory at these offsets, so they move only a blob's bytes instead of every whole 4 KiB
/// chunk; `raw_offsets_match_the_stable_vec_layout` pins the layout against `StableVec` itself.
const VEC_DATA_OFFSET: u64 = 64;

/// The shared chunk arena over one stable region.
pub(crate) struct BlobArena<M: Memory> {
    chunks: StableVec<BlobChunk, M>,
    /// The region `chunks` lives in, read and rewritten directly at a blob's byte span.
    memory: M,
}

impl<M: Memory + Clone> BlobArena<M> {
    /// Load-or-create an empty arena over `memory`.
    pub(crate) fn init(memory: M) -> Self {
        let chunks = StableVec::init(memory.clone());
        if chunks.is_empty() {
            // Chunk 0: every class's free list empty.
            chunks.push(&BlobChunk([0; ARENA_CHUNK_BYTES]));
        }
        Self { chunks, memory }
    }

    /// The class whose runs hold `chunks` chunks.
    fn class_of(chunks: u32) -> u32 {
        let class = chunks.next_power_of_two().trailing_zeros();
        assert!(
            (class as usize) < CLASSES,
            "blob exceeds the largest arena class"
        );
        class
    }

    fn read_u64(&self, offset: u64) -> u64 {
        let mut word = [0u8; 8];
        self.memory.read(offset, &mut word);
        u64::from_le_bytes(word)
    }

    /// Offset of class `class`'s free-list head in chunk 0.
    fn head_offset(class: u32) -> u64 {
        Self::chunk_offset(0) + u64::from(class) * 8
    }

    /// A run of class `class`: the head of its free list, or fresh chunks at the frontier.
    fn alloc(&mut self, class: u32) -> u64 {
        let head = self.read_u64(Self::head_offset(class));
        if head != NO_RUN {
            let next = self.read_u64(Self::chunk_offset(head));
            self.memory
                .write(Self::head_offset(class), &next.to_le_bytes());
            return head;
        }
        let start = self.chunks.len();
        for _ in 0..1u64 << class {
            self.chunks.push(&BlobChunk([0; ARENA_CHUNK_BYTES]));
        }
        start
    }

    /// Returns `r`'s run to its class's free list; the owner must not use `r` again.
    pub(crate) fn free(&mut self, r: BlobRef) {
        if r.is_empty() {
            return;
        }
        self.check_extent(r);
        assert!(
            r.chunk_count.is_power_of_two() && r.chunk_start != NO_RUN,
            "freed ref is not a run of this arena"
        );
        let class = Self::class_of(r.chunk_count);
        let head = self.read_u64(Self::head_offset(class));
        self.memory
            .write(Self::chunk_offset(r.chunk_start), &head.to_le_bytes());
        self.memory
            .write(Self::head_offset(class), &r.chunk_start.to_le_bytes());
    }

    /// Chunks the arena holds, header and free runs included: its high-water mark.
    #[cfg(test)]
    pub(crate) fn chunk_total(&self) -> u64 {
        self.chunks.len()
    }

    /// Byte offset of chunk `index` in the region.
    fn chunk_offset(index: u64) -> u64 {
        VEC_DATA_OFFSET + index * ARENA_CHUNK_BYTES as u64
    }

    /// Asserts `r` lies inside the arena's chunks.
    fn check_extent(&self, r: BlobRef) {
        assert!(
            r.chunk_start + u64::from(r.chunk_count) <= self.chunks.len(),
            "blob ref exceeds arena extent"
        );
    }

    /// Stores `bytes` in a run of its class and returns its locator.
    pub(crate) fn put(&mut self, bytes: &[u8]) -> BlobRef {
        if bytes.is_empty() {
            return BlobRef::EMPTY;
        }
        let capacity = BlobRef::chunk_count_for(bytes.len()).next_power_of_two();
        let chunk_start = self.alloc(Self::class_of(capacity));
        self.memory.write(Self::chunk_offset(chunk_start), bytes);
        BlobRef {
            chunk_start,
            chunk_count: capacity,
            byte_len: bytes.len() as u32,
        }
    }

    /// Stores `bytes` in `old`'s run while they fit it; otherwise frees that run and stores
    /// them in one of their class. Readers stop at `byte_len`, so only the bytes are written.
    pub(crate) fn write_over(&mut self, old: BlobRef, bytes: &[u8]) -> BlobRef {
        let needed = BlobRef::chunk_count_for(bytes.len());
        if needed > 0 && !old.is_empty() && needed <= old.chunk_count {
            self.check_extent(old);
            self.memory
                .write(Self::chunk_offset(old.chunk_start), bytes);
            return BlobRef {
                byte_len: bytes.len() as u32,
                ..old
            };
        }
        self.free(old);
        self.put(bytes)
    }

    /// Reads back the bytes addressed by `r` (empty slice for [`BlobRef::EMPTY`]).
    pub(crate) fn read(&self, r: BlobRef) -> Vec<u8> {
        if r.is_empty() {
            return Vec::new();
        }
        self.check_extent(r);
        let mut out = vec![0u8; r.byte_len as usize];
        self.memory
            .read(Self::chunk_offset(r.chunk_start), &mut out);
        out
    }

    /// Reads `buf.len()` bytes of the blob `r` from byte `at`. Panics past the blob's end.
    pub(crate) fn read_at(&self, r: BlobRef, at: usize, buf: &mut [u8]) {
        assert!(
            at + buf.len() <= r.byte_len as usize,
            "read past the blob's end"
        );
        self.check_extent(r);
        self.memory
            .read(Self::chunk_offset(r.chunk_start) + at as u64, buf);
    }

    /// Overwrites the blob `r`'s bytes from `at` with `bytes`, in place. Panics past its end.
    pub(crate) fn write_at(&mut self, r: BlobRef, at: usize, bytes: &[u8]) {
        assert!(
            at + bytes.len() <= r.byte_len as usize,
            "write past the blob's end"
        );
        self.check_extent(r);
        self.memory
            .write(Self::chunk_offset(r.chunk_start) + at as u64, bytes);
    }

    /// Whether `r` holds exactly `bytes`, reading only when the lengths agree.
    pub(crate) fn matches(&self, r: BlobRef, bytes: &[u8]) -> bool {
        if r.byte_len as usize != bytes.len() {
            return false;
        }
        if r.is_empty() {
            return true;
        }
        self.check_extent(r);
        let mut stack = [0u8; 64];
        let mut heap = Vec::new();
        let buf = match stack.get_mut(..bytes.len()) {
            Some(buf) => buf,
            None => {
                heap.resize(bytes.len(), 0);
                &mut heap[..]
            }
        };
        self.memory.read(Self::chunk_offset(r.chunk_start), buf);
        buf == bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ic_stable_structures::VectorMemory;

    fn arena() -> BlobArena<VectorMemory> {
        BlobArena::init(VectorMemory::default())
    }

    #[test]
    fn raw_offsets_match_the_stable_vec_layout() {
        let mut a = arena();
        let first = a.put(b"lead");
        let multi: Vec<u8> = (0..ARENA_CHUNK_BYTES * 2 + 17).map(|i| i as u8).collect();
        let r = a.put(&multi);
        // Reassemble through StableVec's own reads, chunk by chunk.
        let via_vec: Vec<u8> = (r.chunk_start..r.chunk_start + u64::from(r.chunk_count))
            .flat_map(|index| a.chunks.get(index).unwrap().0)
            .take(multi.len())
            .collect();
        assert_eq!(via_vec, multi);
        assert_eq!(a.read(r), multi);
        assert_eq!(a.read(first), b"lead");
        // An in-place rewrite lands where StableVec reads it.
        let rewritten: Vec<u8> = multi.iter().map(|b| b ^ 0x5A).collect();
        assert_eq!(a.write_over(r, &rewritten), r);
        assert_eq!(
            a.chunks.get(r.chunk_start + 1).unwrap().0[..],
            rewritten[ARENA_CHUNK_BYTES..ARENA_CHUNK_BYTES * 2]
        );
        assert_eq!(a.read(r), rewritten);
        assert!(a.matches(first, b"lead"));
        assert!(!a.matches(first, b"leaf"));
        assert!(!a.matches(first, b"leads"));
        assert!(a.matches(r, &rewritten));
        // A span inside a multi-chunk blob reads and rewrites in place.
        let mut span = [0u8; 8];
        a.read_at(r, ARENA_CHUNK_BYTES - 4, &mut span);
        assert_eq!(
            span[..],
            rewritten[ARENA_CHUNK_BYTES - 4..ARENA_CHUNK_BYTES + 4]
        );
        a.write_at(r, ARENA_CHUNK_BYTES - 4, &[7; 8]);
        let mut expected = rewritten.clone();
        expected[ARENA_CHUNK_BYTES - 4..ARENA_CHUNK_BYTES + 4].fill(7);
        assert_eq!(a.read(r), expected);
    }

    #[test]
    fn round_trips_empty_single_and_multi_chunk_blobs() {
        let mut a = arena();
        let empty_ref = a.put(b"");
        assert_eq!(a.read(empty_ref), Vec::<u8>::new());

        let small = b"hello postings".to_vec();
        let small_ref = a.put(&small);
        assert_eq!(small_ref.chunk_count, 1);
        assert_eq!(a.read(small_ref), small);

        // 2.5 chunks of deterministic pseudo-random bytes.
        let big: Vec<u8> = (0..ARENA_CHUNK_BYTES * 5 / 2)
            .map(|i| (i % 251) as u8)
            .collect();
        let big_ref = a.put(&big);
        // Three chunks' worth takes the next power-of-two run.
        assert_eq!(big_ref.chunk_count, 4);
        assert_eq!(big_ref.byte_len as usize, big.len());
        assert_eq!(a.read(big_ref), big);
    }

    #[test]
    fn same_chunk_count_rewrites_in_place_and_other_sizes_relocate() {
        let mut a = arena();
        let first = a.put(&vec![7u8; ARENA_CHUNK_BYTES]);

        // Same-size overwrite must stay in place and take effect.
        let second = a.write_over(first, &vec![9u8; ARENA_CHUNK_BYTES]);
        assert_eq!(second.chunk_start, first.chunk_start, "in place");
        assert_eq!(second.chunk_count, 1);
        assert_eq!(a.read(second), vec![9u8; ARENA_CHUNK_BYTES]);

        // Growth allocates a fresh run at the frontier and spans two chunks.
        let third = a.write_over(second, &vec![1u8; ARENA_CHUNK_BYTES + 1]);
        assert!(third.chunk_start > first.chunk_start, "relocated");
        assert_eq!(third.chunk_count, 2);
        assert_eq!(a.read(third), vec![1u8; ARENA_CHUNK_BYTES + 1]);

        // Shrink-to-empty detaches entirely.
        let fourth = a.write_over(third, b"");
        assert!(fourth.is_empty());
        assert_eq!(a.read(fourth), Vec::<u8>::new());
    }

    #[test]
    fn freed_runs_serve_the_next_blob_of_their_class() {
        let mut a = arena();
        let one = a.put(b"one chunk");
        let two = a.put(&[3u8; ARENA_CHUNK_BYTES + 1]);
        let frontier = a.chunks.len();
        a.free(two);
        a.free(one);
        // Each class hands back its freed run, last freed first, before the arena grows.
        let again_one = a.put(b"another");
        assert_eq!(again_one.chunk_start, one.chunk_start);
        assert_eq!(a.read(again_one), b"another");
        let again_two = a.put(&[4u8; ARENA_CHUNK_BYTES * 2]);
        assert_eq!(
            (again_two.chunk_start, again_two.chunk_count),
            (two.chunk_start, 2)
        );
        assert_eq!(
            a.chunks.len(),
            frontier,
            "no growth while a run of the class is free"
        );
        // An empty class grows the arena.
        let fresh = a.put(b"third");
        assert_eq!(fresh.chunk_start, frontier);
    }

    #[test]
    fn a_growing_blob_stays_in_place_until_it_outgrows_its_run() {
        let mut a = arena();
        let mut r = a.put(&[1u8; 10]);
        let mut moves = 0;
        let mut bytes = Vec::new();
        for len in 1..=ARENA_CHUNK_BYTES * 16 {
            bytes.push((len % 251) as u8);
            let next = a.write_over(r, &bytes);
            if next.chunk_start != r.chunk_start {
                moves += 1;
            }
            r = next;
        }
        assert_eq!(a.read(r), bytes);
        // One move per doubling: 1 -> 2 -> 4 -> 8 -> 16 chunks.
        assert_eq!(moves, 4);
        assert_eq!(r.chunk_count, 16);
        // Every outgrown run went back to its class, so the arena holds one of each.
        assert_eq!(a.chunks.len(), 1 + 16 + 1 + 2 + 4 + 8);
    }

    #[test]
    fn free_lists_survive_a_reopen() {
        let memory = VectorMemory::default();
        let mut a = BlobArena::init(memory.clone());
        let kept = a.put(b"kept");
        let freed = a.put(b"freed");
        a.free(freed);
        let mut reopened = BlobArena::init(memory);
        assert_eq!(reopened.read(kept), b"kept");
        assert_eq!(reopened.put(b"reused").chunk_start, freed.chunk_start);
    }
}
