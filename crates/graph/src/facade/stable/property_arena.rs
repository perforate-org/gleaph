//! Slots for property bucket bodies, outside the B-tree that finds them.
//!
//! A stable B-tree saves a node by loading and rewriting every value in it, so a bucket body kept
//! as a B-tree value made changing one property rewrite up to eleven buckets. Here each body lives
//! in a slot of a power-of-two size class, and the B-tree holds only its [`Slot`]: a body that
//! keeps its class is rewritten in place and the B-tree is left alone.
//!
//! Layout: [`MAGIC`], the bump offset (`u64`), then the head of each class's free list (`u64`,
//! `0` for none), the slots starting at [`DATA_START`]. A slot holds its body's length (`u32`) and
//! the body; a free slot holds the next free slot of its class.

use ic_stable_structures::storable::Bound;
use ic_stable_structures::{Memory, Storable};
use std::borrow::Cow;

const MAGIC: &[u8; 8] = b"GPROPAR1";
const MIN_CLASS: u8 = 5;
const MAX_CLASS: u8 = 24;
const CLASSES: usize = (MAX_CLASS - MIN_CLASS + 1) as usize;
const BUMP_AT: u64 = 8;
const HEADS_AT: u64 = 16;
const DATA_START: u64 = 256;
const WASM_PAGE: u64 = 65_536;

/// Where a body lives: its slot's offset and size class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Slot {
    at: u64,
    class: u8,
}

impl Storable for Slot {
    const BOUND: Bound = Bound::Bounded {
        max_size: 9,
        is_fixed_size: true,
    };

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(self.into_bytes())
    }

    fn into_bytes(self) -> Vec<u8> {
        let mut out = self.at.to_le_bytes().to_vec();
        out.push(self.class);
        out
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        let bytes = bytes.as_ref();
        Self {
            at: u64::from_le_bytes(bytes[..8].try_into().expect("property slot offset")),
            class: bytes[8],
        }
    }
}

/// The class whose slots fit a body of `len` bytes and its length prefix.
fn class_for(len: usize) -> u8 {
    let need = (len + 4).max(1 << MIN_CLASS);
    let class = need.next_power_of_two().trailing_zeros() as u8;
    assert!(class <= MAX_CLASS, "property body of {len} bytes too large");
    class
}

pub(crate) struct PropertyArena<M: Memory> {
    memory: M,
}

impl<M: Memory> PropertyArena<M> {
    pub(crate) fn init(memory: M) -> Self {
        let arena = Self { memory };
        if arena.memory.size() == 0 {
            arena.grow_to(DATA_START);
            arena.memory.write(0, MAGIC);
            arena.write_u64(BUMP_AT, DATA_START);
        } else {
            let mut magic = [0; 8];
            arena.memory.read(0, &mut magic);
            assert_eq!(&magic, MAGIC, "property arena: unknown layout");
        }
        arena
    }

    pub(crate) fn into_memory(self) -> M {
        self.memory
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
                "property arena: out of stable memory"
            );
        }
    }

    fn head_at(class: u8) -> u64 {
        HEADS_AT + 8 * u64::from(class - MIN_CLASS)
    }

    pub(crate) fn read(&self, slot: Slot) -> Vec<u8> {
        let mut len = [0; 4];
        self.memory.read(slot.at, &mut len);
        let mut body = vec![0; u32::from_le_bytes(len) as usize];
        self.memory.read(slot.at + 4, &mut body);
        body
    }

    fn write_body(&self, slot: Slot, body: &[u8]) {
        let mut out = Vec::with_capacity(body.len() + 4);
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(body);
        self.memory.write(slot.at, &out);
    }

    /// A slot holding `body`.
    pub(crate) fn put(&mut self, body: &[u8]) -> Slot {
        let class = class_for(body.len());
        let head_at = Self::head_at(class);
        let head = self.read_u64(head_at);
        let at = if head != 0 {
            self.write_u64(head_at, self.read_u64(head));
            head
        } else {
            let at = self.read_u64(BUMP_AT);
            let end = at + (1 << class);
            self.grow_to(end);
            self.write_u64(BUMP_AT, end);
            at
        };
        let slot = Slot { at, class };
        self.write_body(slot, body);
        slot
    }

    /// `slot` holding `body` instead: the same slot when its class still fits, else a new one.
    pub(crate) fn replace(&mut self, slot: Slot, body: &[u8]) -> Slot {
        if class_for(body.len()) == slot.class {
            self.write_body(slot, body);
            slot
        } else {
            self.free(slot);
            self.put(body)
        }
    }

    pub(crate) fn free(&mut self, slot: Slot) {
        let head_at = Self::head_at(slot.class);
        self.write_u64(slot.at, self.read_u64(head_at));
        self.write_u64(head_at, slot.at);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ic_stable_structures::VectorMemory;

    #[test]
    fn slots_hold_bodies_and_reuse_freed_ones() {
        let mut arena = PropertyArena::init(VectorMemory::default());
        let small = arena.put(b"abc");
        let large = arena.put(&[7; 5000]);
        assert_eq!(arena.read(small), b"abc");
        assert_eq!(arena.read(large), vec![7; 5000]);
        // A body that keeps its class stays in its slot.
        let small_again = arena.replace(small, b"abcdef");
        assert_eq!(small_again, small);
        assert_eq!(arena.read(small_again), b"abcdef");
        // One that leaves it frees the slot, which the next body of that class reuses.
        let moved = arena.replace(small_again, &[1; 100]);
        assert_ne!(moved, small);
        let reused = arena.put(b"xy");
        assert_eq!(reused, small);
        assert_eq!(arena.read(moved), vec![1; 100]);
        assert_eq!(arena.read(large), vec![7; 5000]);
        // Reopening keeps the bump offset and the free lists.
        let memory = arena.into_memory();
        let mut reopened = PropertyArena::init(memory);
        assert_eq!(reopened.read(reused), b"xy");
        let fresh = reopened.put(b"z");
        assert_ne!(fresh, reused);
    }

    #[test]
    fn classes_fit_bodies_with_their_length() {
        assert_eq!(class_for(0), MIN_CLASS);
        assert_eq!(class_for(28), 5);
        assert_eq!(class_for(29), 6);
        assert_eq!(class_for(60), 6);
        assert_eq!(class_for(61), 7);
    }
}
