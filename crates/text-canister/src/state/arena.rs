//! Dense variable-length byte store backing the swapped regions (plan 0295).
//!
//! `ic_stable_structures::vec::Vec` reserves a full `max_size` slot per element, so
//! variable-size blobs cannot live in a stable vector directly without capping their
//! length or wasting space on every slot. This module owns the one canonical dense
//! alternative: a slot arena ([`BlobArena`]) addressed by fixed-size [`BlobRef`] records that
//! themselves live in plain dense vectors indexed by `term_id` / deque slot.
//!
//! A blob of up to [`HELD_MAX`] bytes takes no slot: its ref holds it. Most term strings and the
//! posting lists of rare terms are that short, and in a slot of their own each took a 256-byte
//! chunk, most of the arena on a Zipf corpus.
//!
//! Allocation: a longer blob takes a slot of a size class, four to a doubling from 16 bytes, so
//! a slot is at most a quarter larger than its blob past the smallest. A blob keeps its slot
//! while it fits, so a rewrite that grows or shrinks within the slot stays **in place** and a
//! list growing by appends moves only when it passes its slot. A slot a blob leaves (outgrowing
//! it, or dropped by its owner through [`BlobArena::free`]) joins its class's free list and is
//! handed to the next blob of that class before the arena grows. The ref keeps the blob's length,
//! so a slot holds only its bytes.
//!
//! Layout: [`MAGIC`], the bump offset (`u64`), the head of each class's free list (`u64`, `0` for
//! none), then from [`DATA_START`] the slots. A free slot keeps the next free slot of its class
//! in its first eight bytes.

use ic_stable_structures::Memory;
use ic_stable_structures::storable::{Bound as SBound, Storable};
use std::borrow::Cow;

const MAGIC: &[u8; 8] = b"TXTARN02";
/// Size classes per doubling, as a shift.
const SUB_BITS: u32 = 2;
const SUBS: u64 = 1 << SUB_BITS;
/// The smallest slot, 16 bytes: `SUBS << MIN_SHIFT`.
const MIN_SLOT_SHIFT: u32 = 4;
const MIN_SHIFT: u32 = MIN_SLOT_SHIFT - SUB_BITS;
/// The largest slot, 4 GiB, past any blob a `u32` length describes.
const MAX_SLOT_SHIFT: u32 = 32;
const CLASSES: usize = ((MAX_SLOT_SHIFT - MIN_SLOT_SHIFT) as usize) * SUBS as usize + 1;
const BUMP_AT: u64 = 8;
const HEADS_AT: u64 = 16;
const DATA_START: u64 = HEADS_AT + 8 * CLASSES as u64;
const WASM_PAGE: u64 = 65_536;

/// Bytes of a blob a [`BlobRef`] holds itself.
pub(crate) const HELD_MAX: usize = 15;
/// A held ref's last byte, plus the blob's length; a stored ref's last byte is `0`.
const HELD_TAG: u8 = 0x80;

/// Bytes of a class's slots: [`SUBS`] steps per doubling from 16.
fn class_bytes(class: u8) -> u64 {
    let class = u64::from(class);
    (SUBS + (class & (SUBS - 1))) << ((class >> SUB_BITS) as u32 + MIN_SHIFT)
}

/// The class whose slots fit `len` bytes.
fn class_for(len: usize) -> u8 {
    let need = (len as u64).max(SUBS << MIN_SHIFT);
    // `need - 1` lies in `[2^top, 2^(top + 1))`; its top `SUB_BITS + 1` bits, rounded up, are the
    // class's mantissa in `(SUBS, 2 * SUBS]`.
    let top = 63 - (need - 1).leading_zeros();
    let shift = top - SUB_BITS;
    let mantissa = ((need - 1) >> shift) + 1;
    let class = if mantissa == 2 * SUBS {
        u64::from(shift + 1 - MIN_SHIFT) << SUB_BITS
    } else {
        (u64::from(shift - MIN_SHIFT) << SUB_BITS) | (mantissa - SUBS)
    };
    assert!((class as usize) < CLASSES, "blob of {len} bytes too large");
    class as u8
}

/// Locator for one byte string inside a [`BlobArena`]: sixteen bytes holding either the blob
/// itself, when it has at most [`HELD_MAX`] bytes, or its slot's offset (`u64`), its length
/// (`u32`) and its slot's class. All zeros is the empty blob.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct BlobRef([u8; 16]);

impl BlobRef {
    /// The empty-blob locator.
    pub(crate) const EMPTY: Self = Self([0; 16]);

    fn held(bytes: &[u8]) -> Self {
        let mut out = [0; 16];
        out[..bytes.len()].copy_from_slice(bytes);
        out[15] = HELD_TAG | bytes.len() as u8;
        Self(out)
    }

    fn stored(at: u64, len: usize, class: u8) -> Self {
        let mut out = [0; 16];
        out[0..8].copy_from_slice(&at.to_le_bytes());
        out[8..12].copy_from_slice(&(len as u32).to_le_bytes());
        out[12] = class;
        Self(out)
    }

    /// The blob itself, when the ref holds it.
    fn held_bytes(&self) -> Option<&[u8]> {
        let tag = self.0[15];
        (tag & HELD_TAG != 0).then(|| &self.0[..usize::from(tag & !HELD_TAG)])
    }

    fn at(self) -> u64 {
        u64::from_le_bytes(self.0[0..8].try_into().expect("fixed width"))
    }

    fn class(self) -> u8 {
        self.0[12]
    }

    /// Bytes of the blob.
    pub(crate) fn len(self) -> usize {
        match self.held_bytes() {
            Some(bytes) => bytes.len(),
            None => u32::from_le_bytes(self.0[8..12].try_into().expect("fixed width")) as usize,
        }
    }

    /// True when the ref addresses no bytes.
    pub(crate) fn is_empty(self) -> bool {
        self.len() == 0
    }

    /// True when the blob lives in a slot of the arena.
    fn is_stored(self) -> bool {
        self.held_bytes().is_none() && !self.is_empty()
    }
}

/// Fixed-size `Storable` carrier for [`BlobRef`]. The raw bytes are shared with
/// [`crate::state`] record packing.
#[derive(Clone, Copy)]
pub(crate) struct BlobRefSlot(pub(crate) [u8; 16]);

impl From<BlobRef> for BlobRefSlot {
    fn from(r: BlobRef) -> Self {
        Self(r.0)
    }
}

impl From<BlobRefSlot> for BlobRef {
    fn from(slot: BlobRefSlot) -> Self {
        Self(slot.0)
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

/// The shared slot arena over one stable region.
pub(crate) struct BlobArena<M: Memory> {
    memory: M,
}

impl<M: Memory> BlobArena<M> {
    /// Load-or-create an empty arena over `memory`.
    pub(crate) fn init(memory: M) -> Self {
        let arena = Self { memory };
        if arena.memory.size() == 0 {
            arena.grow_to(DATA_START);
            arena.memory.write(0, MAGIC);
            arena.write_u64(BUMP_AT, DATA_START);
        } else {
            let mut magic = [0; 8];
            arena.memory.read(0, &mut magic);
            assert_eq!(&magic, MAGIC, "blob arena: unknown layout");
        }
        arena
    }

    fn read_u64(&self, at: u64) -> u64 {
        let mut word = [0; 8];
        self.memory.read(at, &mut word);
        u64::from_le_bytes(word)
    }

    fn write_u64(&self, at: u64, value: u64) {
        self.memory.write(at, &value.to_le_bytes());
    }

    fn grow_to(&self, end: u64) {
        let pages = end.div_ceil(WASM_PAGE);
        let have = self.memory.size();
        if pages > have {
            assert!(
                self.memory.grow(pages - have) >= 0,
                "blob arena: out of stable memory"
            );
        }
    }

    fn head_at(class: u8) -> u64 {
        HEADS_AT + 8 * u64::from(class)
    }

    /// A slot of class `class`: the head of its free list, or fresh bytes at the bump end.
    fn alloc(&mut self, class: u8) -> u64 {
        let head_at = Self::head_at(class);
        let head = self.read_u64(head_at);
        if head != 0 {
            self.write_u64(head_at, self.read_u64(head));
            return head;
        }
        let at = self.read_u64(BUMP_AT);
        let end = at + class_bytes(class);
        self.grow_to(end);
        self.write_u64(BUMP_AT, end);
        at
    }

    /// Returns `r`'s slot to its class's free list; the owner must not use `r` again.
    pub(crate) fn free(&mut self, r: BlobRef) {
        if !r.is_stored() {
            return;
        }
        self.check_extent(r);
        let head_at = Self::head_at(r.class());
        self.write_u64(r.at(), self.read_u64(head_at));
        self.write_u64(head_at, r.at());
    }

    /// Bytes the arena spans, header and free slots included: its high-water mark.
    #[cfg(test)]
    pub(crate) fn high_water(&self) -> u64 {
        self.read_u64(BUMP_AT)
    }

    /// Asserts `r`'s slot lies inside the arena.
    fn check_extent(&self, r: BlobRef) {
        assert!(
            r.at() >= DATA_START && r.at() + class_bytes(r.class()) <= self.read_u64(BUMP_AT),
            "blob ref exceeds arena extent"
        );
    }

    /// Stores `bytes`, in its ref when they are short enough, and returns the ref.
    pub(crate) fn put(&mut self, bytes: &[u8]) -> BlobRef {
        if bytes.len() <= HELD_MAX {
            return if bytes.is_empty() {
                BlobRef::EMPTY
            } else {
                BlobRef::held(bytes)
            };
        }
        let class = class_for(bytes.len());
        let at = self.alloc(class);
        self.memory.write(at, bytes);
        BlobRef::stored(at, bytes.len(), class)
    }

    /// Stores `bytes` in `old`'s slot while they fit it; otherwise frees that slot and stores
    /// them anew. Readers stop at the ref's length, so only the bytes are written.
    pub(crate) fn write_over(&mut self, old: BlobRef, bytes: &[u8]) -> BlobRef {
        if old.is_stored()
            && bytes.len() > HELD_MAX
            && bytes.len() as u64 <= class_bytes(old.class())
        {
            self.check_extent(old);
            self.memory.write(old.at(), bytes);
            return BlobRef::stored(old.at(), bytes.len(), old.class());
        }
        self.free(old);
        self.put(bytes)
    }

    /// Reads back the bytes addressed by `r` (empty for [`BlobRef::EMPTY`]).
    pub(crate) fn read(&self, r: BlobRef) -> Vec<u8> {
        if let Some(bytes) = r.held_bytes() {
            return bytes.to_vec();
        }
        if r.is_empty() {
            return Vec::new();
        }
        self.check_extent(r);
        let mut out = vec![0u8; r.len()];
        self.memory.read(r.at(), &mut out);
        out
    }

    /// Reads `buf.len()` bytes of the blob `r` from byte `at`. Panics past the blob's end.
    pub(crate) fn read_at(&self, r: BlobRef, at: usize, buf: &mut [u8]) {
        assert!(at + buf.len() <= r.len(), "read past the blob's end");
        if let Some(bytes) = r.held_bytes() {
            buf.copy_from_slice(&bytes[at..at + buf.len()]);
            return;
        }
        self.check_extent(r);
        self.memory.read(r.at() + at as u64, buf);
    }

    /// Overwrites the blob `r`'s bytes from `at` with `bytes`, in place, and returns its ref,
    /// which changes when `r` holds the blob itself. Panics past its end.
    pub(crate) fn write_at(&mut self, r: BlobRef, at: usize, bytes: &[u8]) -> BlobRef {
        assert!(at + bytes.len() <= r.len(), "write past the blob's end");
        if r.held_bytes().is_some() {
            let mut out = r;
            out.0[at..at + bytes.len()].copy_from_slice(bytes);
            return out;
        }
        self.check_extent(r);
        self.memory.write(r.at() + at as u64, bytes);
        r
    }

    /// Whether `r` holds exactly `bytes`, reading only when the lengths agree.
    pub(crate) fn matches(&self, r: BlobRef, bytes: &[u8]) -> bool {
        if r.len() != bytes.len() {
            return false;
        }
        if let Some(held) = r.held_bytes() {
            return held == bytes;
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
        self.memory.read(r.at(), buf);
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

    fn bytes(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| (i as u8).wrapping_mul(31) ^ seed)
            .collect()
    }

    #[test]
    fn classes_fit_blobs_and_step_by_a_quarter() {
        assert_eq!(class_bytes(0), 16);
        assert_eq!(class_bytes(CLASSES as u8 - 1), 1 << MAX_SLOT_SHIFT);
        assert_eq!(class_for(16), 0);
        assert_eq!(class_for(17), 1);
        for len in HELD_MAX + 1..70_000 {
            let class = class_for(len);
            assert!(class_bytes(class) >= len as u64, "{len} fits");
            assert!(
                class == 0 || class_bytes(class - 1) < len as u64,
                "{len} smallest"
            );
        }
        for class in 1..CLASSES as u8 {
            assert!(class_bytes(class) > class_bytes(class - 1));
            assert!(class_bytes(class) * 4 <= class_bytes(class - 1) * 5);
            assert_eq!(class_bytes(class) % 4, 0, "slots stay four-byte aligned");
        }
    }

    #[test]
    fn a_ref_holds_a_blob_of_up_to_fifteen_bytes() {
        let mut a = arena();
        let start = a.high_water();
        for len in 0..=HELD_MAX {
            let blob = bytes(len, 7);
            let r = a.put(&blob);
            assert_eq!(r.len(), len);
            assert_eq!(r.is_empty(), len == 0);
            assert_eq!(a.read(r), blob);
            assert!(a.matches(r, &blob));
            assert_eq!(BlobRef::from(BlobRefSlot::from(r)), r);
            // Zero bytes are kept too: the length is in the tag.
            let zeros = vec![0; len];
            let held_zeros = a.put(&zeros);
            assert_eq!(a.read(held_zeros), zeros);
            a.free(r);
        }
        assert_eq!(a.put(b""), BlobRef::EMPTY);
        assert_eq!(a.high_water(), start, "held blobs take no slot");
        // In-place span reads and writes change the ref itself.
        let r = a.put(b"0123456789");
        let mut span = [0; 3];
        a.read_at(r, 4, &mut span);
        assert_eq!(&span, b"456");
        let r = a.write_at(r, 4, b"xyz");
        assert_eq!(a.read(r), b"0123xyz789");
    }

    #[test]
    fn round_trips_stored_blobs_of_every_size() {
        let mut a = arena();
        let mut refs = Vec::new();
        for len in [16, 17, 255, 256, 257, 1000, 4096, 70_000] {
            let blob = bytes(len, len as u8);
            let r = a.put(&blob);
            assert_eq!(r.len(), len);
            refs.push((r, blob));
        }
        for (r, blob) in &refs {
            assert_eq!(&a.read(*r), blob);
            assert!(a.matches(*r, blob));
            let mut other = blob.clone();
            other[0] ^= 1;
            assert!(!a.matches(*r, &other));
            assert!(!a.matches(*r, &blob[1..]));
        }
        // A span inside a blob reads and rewrites in place.
        let (r, blob) = refs[5].clone();
        let mut span = [0u8; 8];
        a.read_at(r, 500, &mut span);
        assert_eq!(span[..], blob[500..508]);
        assert_eq!(a.write_at(r, 500, &[7; 8]), r);
        let mut expected = blob.clone();
        expected[500..508].fill(7);
        assert_eq!(a.read(r), expected);
    }

    #[test]
    fn a_blob_keeps_its_slot_while_it_fits() {
        let mut a = arena();
        let first = a.put(&bytes(40, 1));
        // Shrinking or growing within the slot stays in place.
        let second = a.write_over(first, &bytes(17, 2));
        assert_eq!(second.at(), first.at(), "in place");
        assert_eq!(a.read(second), bytes(17, 2));
        let third = a.write_over(second, &bytes(40, 3));
        assert_eq!(third.at(), first.at());
        // Growth past the slot moves the blob and frees the slot.
        let fourth = a.write_over(third, &bytes(41, 4));
        assert_ne!(fourth.at(), first.at());
        assert_eq!(a.read(fourth), bytes(41, 4));
        assert_eq!(
            a.put(&bytes(33, 5)).at(),
            first.at(),
            "the freed slot is reused"
        );
        // Shrinking to fifteen bytes or fewer moves the blob into its ref.
        let held = a.write_over(fourth, &bytes(15, 6));
        assert!(!held.is_stored());
        assert_eq!(a.read(held), bytes(15, 6));
        assert_eq!(a.put(&bytes(48, 7)).at(), fourth.at());
        // Shrinking to nothing detaches entirely.
        let empty = a.write_over(held, b"");
        assert!(empty.is_empty());
    }

    #[test]
    fn a_growing_blob_moves_once_a_size_class() {
        let mut a = arena();
        let mut r = a.put(&[1u8; 1]);
        let mut moves = 0;
        let mut blob = Vec::new();
        for len in 1..=4096usize {
            blob.push((len % 251) as u8);
            let next = a.write_over(r, &blob);
            if next.is_stored() && (!r.is_stored() || next.at() != r.at()) {
                moves += 1;
            }
            r = next;
        }
        assert_eq!(a.read(r), blob);
        // Into a slot once, then once a class from 16 bytes to 4096: four a doubling over
        // eight doublings.
        assert_eq!(moves, 1 + 4 * 8);
    }

    #[test]
    fn free_lists_survive_a_reopen() {
        let memory = VectorMemory::default();
        let mut a = BlobArena::init(memory.clone());
        let kept = a.put(&bytes(100, 1));
        let freed = a.put(&bytes(100, 2));
        a.free(freed);
        let mut reopened = BlobArena::init(memory);
        assert_eq!(reopened.read(kept), bytes(100, 1));
        assert_eq!(reopened.put(&bytes(99, 3)).at(), freed.at());
    }
}
