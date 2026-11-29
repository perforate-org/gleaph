//! Slots for property bucket bodies, outside the B-tree that finds them.
//!
//! A stable B-tree saves a node by loading and rewriting every value in it, so a bucket body kept
//! as a B-tree value made changing one property rewrite up to eleven buckets. Here each body lives
//! in a slot of a power-of-two size class, and the B-tree holds only its [`Slot`]: a body that
//! keeps its class is rewritten in place and the B-tree is left alone.
//!
//! A store whose bucket ids are dense, as vertex ids are, finds its buckets' slots in a radix
//! table here rather than in a B-tree: three reads of eight bytes instead of a descent, which cost
//! about 26K instructions and most of a single-vertex read. The table's top level sits in the
//! header; its lower levels are pages taken on first use, so sparse ids cost only the pages they
//! touch.
//!
//! Layout: [`MAGIC`], the bump offset (`u64`), the head of each class's free list (`u64`, `0` for
//! none), the table's entry count (`u64`), its top level ([`TOP`] entries of `u64`), then from
//! [`DATA_START`] the slots and table pages. A slot holds its body's length (`u32`) and the body; a
//! free slot holds the next free slot of its class. A table entry is a page's offset, or at the
//! bottom a slot's offset shifted left eight bits over its class, `0` for none.

use ic_stable_structures::storable::Bound;
use ic_stable_structures::{Memory, Storable};
use std::borrow::Cow;

const MAGIC: &[u8; 8] = b"GPROPAR2";
const MIN_CLASS: u8 = 5;
const MAX_CLASS: u8 = 24;
const CLASSES: usize = (MAX_CLASS - MIN_CLASS + 1) as usize;
const BUMP_AT: u64 = 8;
const HEADS_AT: u64 = 16;
const COUNT_AT: u64 = HEADS_AT + 8 * CLASSES as u64;
const TOP_AT: u64 = 256;
/// Entries of the table's top level; bucket ids are below `TOP << (2 * PAGE_BITS)`.
const TOP: u64 = 1024;
/// Entry bits of a lower table page: 512 entries of eight bytes.
const PAGE_BITS: u32 = 9;
const PAGE_ENTRIES: u64 = 1 << PAGE_BITS;
const PAGE_BYTES: u64 = PAGE_ENTRIES * 8;
const DATA_START: u64 = TOP_AT + TOP * 8;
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

    /// A zeroed table page from the bump end, which only fresh memory lies past.
    fn take_page(&mut self) -> u64 {
        let at = self.read_u64(BUMP_AT);
        self.grow_to(at + PAGE_BYTES);
        self.write_u64(BUMP_AT, at + PAGE_BYTES);
        at
    }

    /// Where `id`'s entry lives at each level: the top entry, the middle page index, the bottom.
    fn table_path(id: u32) -> (u64, u64, u64) {
        let id = u64::from(id);
        let top = id >> (2 * PAGE_BITS);
        assert!(top < TOP, "property table: bucket id {id} out of range");
        (
            TOP_AT + 8 * top,
            (id >> PAGE_BITS) & (PAGE_ENTRIES - 1),
            id & (PAGE_ENTRIES - 1),
        )
    }

    /// The slot of bucket `id`, if it has one.
    pub(crate) fn table_get(&self, id: u32) -> Option<Slot> {
        let (top_at, middle, bottom) = Self::table_path(id);
        let middle_page = self.read_u64(top_at);
        if middle_page == 0 {
            return None;
        }
        let bottom_page = self.read_u64(middle_page + 8 * middle);
        if bottom_page == 0 {
            return None;
        }
        decode_entry(self.read_u64(bottom_page + 8 * bottom))
    }

    /// Sets bucket `id`'s slot, or clears it.
    pub(crate) fn table_set(&mut self, id: u32, slot: Option<Slot>) {
        let (top_at, middle, bottom) = Self::table_path(id);
        let mut middle_page = self.read_u64(top_at);
        if middle_page == 0 {
            if slot.is_none() {
                return;
            }
            middle_page = self.take_page();
            self.write_u64(top_at, middle_page);
        }
        let middle_at = middle_page + 8 * middle;
        let mut bottom_page = self.read_u64(middle_at);
        if bottom_page == 0 {
            if slot.is_none() {
                return;
            }
            bottom_page = self.take_page();
            self.write_u64(middle_at, bottom_page);
        }
        let entry_at = bottom_page + 8 * bottom;
        let had = self.read_u64(entry_at) != 0;
        self.write_u64(entry_at, slot.map_or(0, encode_entry));
        let count = self.read_u64(COUNT_AT);
        match (had, slot.is_some()) {
            (false, true) => self.write_u64(COUNT_AT, count + 1),
            (true, false) => self.write_u64(COUNT_AT, count - 1),
            _ => {}
        }
    }

    /// Buckets the table holds.
    pub(crate) fn table_len(&self) -> u64 {
        self.read_u64(COUNT_AT)
    }

    /// The table entries from `at`, `count` of them, in one read.
    fn read_entries(&self, at: u64, count: u64) -> Vec<u64> {
        let mut bytes = vec![0; (count * 8) as usize];
        self.memory.read(at, &mut bytes);
        bytes
            .as_chunks::<8>()
            .0
            .iter()
            .map(|entry| u64::from_le_bytes(*entry))
            .collect()
    }

    /// Calls `f` with each bucket at or after `from` that has a slot, in id order, until it
    /// returns `true`. Each table page, the top level included, is read once.
    pub(crate) fn table_walk(&self, from: u32, mut f: impl FnMut(u32, Slot) -> bool) {
        let from = u64::from(from);
        let first_top = from >> (2 * PAGE_BITS);
        for (top, middle_page) in (first_top..)
            .zip(self.read_entries(TOP_AT + 8 * first_top, TOP - first_top))
            .filter(|&(_, page)| page != 0)
        {
            let top_base = top << (2 * PAGE_BITS);
            let first_middle = if top == first_top {
                (from >> PAGE_BITS) & (PAGE_ENTRIES - 1)
            } else {
                0
            };
            for (middle, bottom_page) in (first_middle..)
                .zip(self.read_entries(middle_page + 8 * first_middle, PAGE_ENTRIES - first_middle))
                .filter(|&(_, page)| page != 0)
            {
                let middle_base = top_base | (middle << PAGE_BITS);
                let first_bottom = if middle_base == from & !(PAGE_ENTRIES - 1) {
                    from & (PAGE_ENTRIES - 1)
                } else {
                    0
                };
                for (bottom, entry) in (first_bottom..).zip(
                    self.read_entries(bottom_page + 8 * first_bottom, PAGE_ENTRIES - first_bottom),
                ) {
                    if let Some(slot) = decode_entry(entry)
                        && f((middle_base | bottom) as u32, slot)
                    {
                        return;
                    }
                }
            }
        }
    }
}

fn encode_entry(slot: Slot) -> u64 {
    (slot.at << 8) | u64::from(slot.class)
}

fn decode_entry(entry: u64) -> Option<Slot> {
    (entry != 0).then_some(Slot {
        at: entry >> 8,
        class: entry as u8,
    })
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
    fn the_table_finds_set_slots_and_walks_them_in_order() {
        let mut arena = PropertyArena::init(VectorMemory::default());
        let ids = [
            0u32,
            1,
            511,
            512,
            70_000,
            (1 << 18) - 1,
            1 << 18,
            ((TOP as u32) << 18) - 1,
        ];
        let mut model = std::collections::BTreeMap::new();
        for (n, &id) in ids.iter().enumerate() {
            let slot = arena.put(&vec![n as u8; n + 1]);
            arena.table_set(id, Some(slot));
            model.insert(id, slot);
        }
        assert_eq!(arena.table_len(), model.len() as u64);
        for (&id, &slot) in &model {
            assert_eq!(arena.table_get(id), Some(slot));
        }
        assert_eq!(arena.table_get(2), None);
        assert_eq!(arena.table_get(200_000), None);
        let mut walked = Vec::new();
        arena.table_walk(0, |id, slot| {
            walked.push((id, slot));
            false
        });
        let mut first_two = Vec::new();
        arena.table_walk(1, |id, _| {
            first_two.push(id);
            first_two.len() == 2
        });
        assert_eq!(first_two, [1, 511]);
        assert_eq!(
            walked,
            model
                .iter()
                .map(|(&id, &slot)| (id, slot))
                .collect::<Vec<_>>()
        );
        arena.table_set(511, None);
        arena.table_set(3, None);
        assert_eq!(arena.table_get(511), None);
        assert_eq!(arena.table_len(), model.len() as u64 - 1);
        let mut next = None;
        arena.table_walk(2, |id, _| {
            next = Some(id);
            true
        });
        assert_eq!(next, Some(512));
        // Reopening keeps the table.
        let reopened = PropertyArena::init(arena.into_memory());
        assert_eq!(reopened.table_get(70_000), model.get(&70_000).copied());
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
