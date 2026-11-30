//! Slots for property bucket bodies, outside the B-tree that finds them.
//!
//! A stable B-tree saves a node by loading and rewriting every value in it, so a bucket body kept
//! as a B-tree value made changing one property rewrite up to eleven buckets. Here each body lives
//! in a slot of a size class, four to a doubling ([`SUB_BITS`]), and the B-tree holds only its
//! [`Slot`]: a body that keeps its class is rewritten in place and the B-tree is left alone.
//!
//! A store whose bucket ids are dense, as vertex ids are, finds its buckets' slots in a radix
//! table here rather than in a B-tree: three reads of eight bytes instead of a descent, which cost
//! about 26K instructions and most of a single-vertex read. The table's top level sits in the
//! header; its lower levels are pages taken on first use, so sparse ids cost only the pages they
//! touch.
//!
//! Layout: [`MAGIC`], the bump offset (`u64`), the head of each class's free list (`u64`, `0` for
//! none), the table's entry count (`u64`), its top level ([`TOP`] entries of `u64`) over
//! [`PAGE_LEVELS`] levels of pages, then from
//! [`DATA_START`] the slots and table pages. A slot holds its body's length (a varint) and the body; a
//! free slot holds the next free slot of its class. A table entry is a page's offset, or at the
//! bottom a [`Slot`]'s word, `0` for none. A body of up to seven bytes takes no slot: its word
//! holds it, which keeps an owner of one edge with a small property to the table entry's eight
//! bytes and reads it without a second read.

use ic_stable_structures::storable::Bound;
use ic_stable_structures::{Memory, Storable};
use std::borrow::Cow;

const MAGIC: &[u8; 8] = b"GPROPAR4";
/// Size classes per doubling, as a shift: a slot is at most a quarter larger than its body needs
/// past the smallest class, where doubling classes left up to half of a slot empty and a few bytes
/// more than a power of two took the next one.
const SUB_BITS: u32 = 2;
const SUBS: u64 = 1 << SUB_BITS;
/// The smallest slot, 16 bytes, is `SUBS << MIN_SHIFT`: an owner record of two edges' small
/// properties, or a vertex bucket of two small properties, fits one; one of them fits a word.
const MIN_SLOT_SHIFT: u32 = 4;
const MIN_SHIFT: u32 = MIN_SLOT_SHIFT - SUB_BITS;
/// The largest slot, 16 MiB.
const MAX_SLOT_SHIFT: u32 = 24;
const CLASSES: usize = ((MAX_SLOT_SHIFT - MIN_SLOT_SHIFT) as usize) * SUBS as usize + 1;
const BUMP_AT: u64 = 8;
const HEADS_AT: u64 = 16;
const COUNT_AT: u64 = HEADS_AT + 8 * CLASSES as u64;
const TOP_AT: u64 = COUNT_AT + 8;
/// Id bits the table's top level takes; the page levels below it take the rest of a `u32`.
const TOP_BITS: u32 = 5;
const TOP: u64 = 1 << TOP_BITS;
/// Page levels below the top.
const PAGE_LEVELS: u32 = 3;
/// Entry bits of a lower table page: 512 entries of eight bytes.
const PAGE_BITS: u32 = 9;
const PAGE_ENTRIES: u64 = 1 << PAGE_BITS;
const PAGE_BYTES: u64 = PAGE_ENTRIES * 8;
const DATA_START: u64 = TOP_AT + TOP * 8;
const WASM_PAGE: u64 = 65_536;

/// Where a body lives: a slot's offset and size class, or for a body of up to [`HELD_MAX`] bytes
/// the body itself, held in the word a table entry, a directory or the tree keeps. One word either
/// way: a slot's offset shifted left eight bits over its class, or the body shifted left eight bits
/// over [`HELD_TAG`] plus its length. Never `0`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Slot(u64);

/// Bytes of a body a [`Slot`] holds itself.
const HELD_MAX: usize = 7;
/// A held body's low byte, plus its length: above every class.
const HELD_TAG: u8 = 0xF8;
const _: () = assert!(CLASSES < HELD_TAG as usize);

impl Slot {
    fn stored(at: u64, class: u8) -> Self {
        Self((at << 8) | u64::from(class))
    }

    fn held(body: &[u8]) -> Self {
        let mut word = [0; 8];
        word[0] = HELD_TAG + body.len() as u8;
        word[1..=body.len()].copy_from_slice(body);
        Self(u64::from_le_bytes(word))
    }

    /// The held body, when this slot holds one rather than naming a stored one.
    fn held_body(self) -> Option<Vec<u8>> {
        let tag = self.0 as u8;
        (tag >= HELD_TAG).then(|| self.0.to_le_bytes()[1..=usize::from(tag - HELD_TAG)].to_vec())
    }

    fn at(self) -> u64 {
        self.0 >> 8
    }

    fn class(self) -> u8 {
        self.0 as u8
    }

    /// The slot as one word, never `0`.
    pub(crate) fn to_word(self) -> u64 {
        self.0
    }

    /// The slot a word names, if it names one.
    pub(crate) fn from_word(word: u64) -> Option<Self> {
        (word != 0).then_some(Self(word))
    }
}

impl Storable for Slot {
    const BOUND: Bound = Bound::Bounded {
        max_size: 8,
        is_fixed_size: true,
    };

    fn to_bytes(&self) -> Cow<'_, [u8]> {
        Cow::Owned(self.into_bytes())
    }

    fn into_bytes(self) -> Vec<u8> {
        self.0.to_le_bytes().to_vec()
    }

    fn from_bytes(bytes: Cow<'_, [u8]>) -> Self {
        Self(u64::from_le_bytes(
            bytes.as_ref().try_into().expect("property slot word"),
        ))
    }
}

/// Bytes [`PropertyArena::read`] reads first: the length and, for most bodies, the whole body.
const HEAD: usize = 64;
/// Bytes of the longest length prefix: a varint of a body below 16 MiB.
const LEN_MAX: usize = 4;

/// Bytes of the varint length prefix of a body of `len` bytes.
fn len_bytes(len: usize) -> usize {
    match len {
        0..0x80 => 1,
        0x80..0x4000 => 2,
        0x4000..0x20_0000 => 3,
        _ => 4,
    }
}

fn write_len(out: &mut Vec<u8>, mut len: usize) {
    while len >= 0x80 {
        out.push(len as u8 | 0x80);
        len >>= 7;
    }
    out.push(len as u8);
}

/// A body's length from the start of its slot, and the bytes its prefix takes.
fn read_len(head: &[u8]) -> (usize, usize) {
    let mut len = 0;
    for (at, &byte) in head[..LEN_MAX].iter().enumerate() {
        len |= usize::from(byte & 0x7F) << (7 * at);
        if byte & 0x80 == 0 {
            return (len, at + 1);
        }
    }
    panic!("property arena: corrupt body length");
}

/// Bytes of a class's slots: [`SUBS`] steps per doubling from 16.
fn class_bytes(class: u8) -> u64 {
    let class = u64::from(class);
    (SUBS + (class & (SUBS - 1))) << ((class >> SUB_BITS) as u32 + MIN_SHIFT)
}

/// The class whose slots fit a body of `len` bytes and its length prefix.
fn class_for(len: usize) -> u8 {
    let need = ((len + len_bytes(len)) as u64).max(SUBS << MIN_SHIFT);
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
    assert!(
        (class as usize) < CLASSES,
        "property body of {len} bytes too large"
    );
    class as u8
}

pub(crate) struct PropertyArena<M: Memory> {
    memory: M,
    /// The table's entry count, kept here as well as at `COUNT_AT` so asking it reads no memory.
    count: u64,
}

impl<M: Memory> PropertyArena<M> {
    pub(crate) fn init(memory: M) -> Self {
        let mut arena = Self { memory, count: 0 };
        if arena.memory.size() == 0 {
            arena.grow_to(DATA_START);
            arena.memory.write(0, MAGIC);
            arena.write_u64(BUMP_AT, DATA_START);
        } else {
            let mut magic = [0; 8];
            arena.memory.read(0, &mut magic);
            assert_eq!(&magic, MAGIC, "property arena: unknown layout");
            arena.count = arena.read_u64(COUNT_AT);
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
        HEADS_AT + 8 * u64::from(class)
    }

    /// `slot`'s body: one read for a body that fits the first [`HEAD`] bytes, as most do.
    pub(crate) fn read(&self, slot: Slot) -> Vec<u8> {
        if let Some(body) = slot.held_body() {
            return body;
        }
        let mut head = [0; HEAD];
        let head_len = (class_bytes(slot.class()) as usize).min(HEAD);
        self.memory.read(slot.at(), &mut head[..head_len]);
        let (len, prefix) = read_len(&head);
        let mut body = vec![0; len];
        let first = len.min(head_len - prefix);
        body[..first].copy_from_slice(&head[prefix..prefix + first]);
        if first < len {
            self.memory
                .read(slot.at() + (prefix + first) as u64, &mut body[first..]);
        }
        body
    }

    fn write_body(&self, slot: Slot, body: &[u8]) {
        let mut out = Vec::with_capacity(body.len() + LEN_MAX);
        write_len(&mut out, body.len());
        out.extend_from_slice(body);
        self.memory.write(slot.at(), &out);
    }

    /// A slot holding `body`.
    pub(crate) fn put(&mut self, body: &[u8]) -> Slot {
        if body.len() <= HELD_MAX {
            return Slot::held(body);
        }
        let class = class_for(body.len());
        let head_at = Self::head_at(class);
        let head = self.read_u64(head_at);
        let at = if head != 0 {
            self.write_u64(head_at, self.read_u64(head));
            head
        } else {
            let at = self.read_u64(BUMP_AT);
            let end = at + class_bytes(class);
            self.grow_to(end);
            self.write_u64(BUMP_AT, end);
            at
        };
        let slot = Slot::stored(at, class);
        self.write_body(slot, body);
        slot
    }

    /// `slot` holding `body` instead: the same slot when its class still fits, else a new one.
    pub(crate) fn replace(&mut self, slot: Slot, body: &[u8]) -> Slot {
        if slot.held_body().is_none()
            && body.len() > HELD_MAX
            && class_for(body.len()) == slot.class()
        {
            self.write_body(slot, body);
            slot
        } else {
            self.free(slot);
            self.put(body)
        }
    }

    pub(crate) fn free(&mut self, slot: Slot) {
        if slot.held_body().is_some() {
            return;
        }
        let head_at = Self::head_at(slot.class());
        self.write_u64(slot.at(), self.read_u64(head_at));
        self.write_u64(head_at, slot.at());
    }

    /// A zeroed table page from the bump end, which only fresh memory lies past.
    fn take_page(&mut self) -> u64 {
        let at = self.read_u64(BUMP_AT);
        self.grow_to(at + PAGE_BYTES);
        self.write_u64(BUMP_AT, at + PAGE_BYTES);
        at
    }

    /// `id`'s index at page level `level` (`0` the top level's pages, `PAGE_LEVELS - 1` the
    /// bottom).
    fn page_index(id: u64, level: u32) -> u64 {
        (id >> (PAGE_BITS * (PAGE_LEVELS - 1 - level))) & (PAGE_ENTRIES - 1)
    }

    fn top_at(id: u64) -> u64 {
        TOP_AT + 8 * (id >> (PAGE_BITS * PAGE_LEVELS))
    }

    /// The slot of entry `id`, if it has one.
    pub(crate) fn table_get(&self, id: u32) -> Option<Slot> {
        let id = u64::from(id);
        let mut entry = self.read_u64(Self::top_at(id));
        for level in 0..PAGE_LEVELS {
            if entry == 0 {
                return None;
            }
            entry = self.read_u64(entry + 8 * Self::page_index(id, level));
        }
        decode_entry(entry)
    }

    /// Sets entry `id`'s slot, or clears it.
    pub(crate) fn table_set(&mut self, id: u32, slot: Option<Slot>) {
        let id = u64::from(id);
        let mut at = Self::top_at(id);
        for level in 0..PAGE_LEVELS {
            let mut page = self.read_u64(at);
            if page == 0 {
                if slot.is_none() {
                    return;
                }
                page = self.take_page();
                self.write_u64(at, page);
            }
            at = page + 8 * Self::page_index(id, level);
        }
        let had = self.read_u64(at) != 0;
        self.write_u64(at, slot.map_or(0, encode_entry));
        match (had, slot.is_some()) {
            (false, true) => self.count += 1,
            (true, false) => self.count -= 1,
            _ => return,
        }
        self.write_u64(COUNT_AT, self.count);
    }

    /// Entries the table holds.
    pub(crate) fn table_len(&self) -> u64 {
        self.count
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

    /// Calls `f` with each entry at or after `from` that has a slot, in id order, until it
    /// returns `true`. Each table page, the top level included, is read once.
    pub(crate) fn table_walk(&self, from: u32, mut f: impl FnMut(u32, Slot) -> bool) {
        let from = u64::from(from);
        let first = from >> (PAGE_BITS * PAGE_LEVELS);
        let tops = self.read_entries(TOP_AT + 8 * first, TOP - first);
        for (top, page) in (first..).zip(tops) {
            if page != 0 && self.walk_page(page, 0, top << (PAGE_BITS * PAGE_LEVELS), from, &mut f)
            {
                return;
            }
        }
    }

    /// [`Self::table_walk`] over the page at `page` of level `level`, whose first id is `base`;
    /// `true` once `f` has.
    fn walk_page(
        &self,
        page: u64,
        level: u32,
        base: u64,
        from: u64,
        f: &mut impl FnMut(u32, Slot) -> bool,
    ) -> bool {
        let span = PAGE_BITS * (PAGE_LEVELS - 1 - level);
        // Only the page holding `from` starts past its first entry.
        let first = if from >> (span + PAGE_BITS) == base >> (span + PAGE_BITS) {
            Self::page_index(from, level)
        } else {
            0
        };
        let entries = self.read_entries(page + 8 * first, PAGE_ENTRIES - first);
        for (index, entry) in (first..).zip(entries) {
            if entry == 0 {
                continue;
            }
            let id = base | (index << span);
            let stop = if level + 1 == PAGE_LEVELS {
                f(id as u32, decode_entry(entry).expect("non-zero entry"))
            } else {
                self.walk_page(entry, level + 1, id, from, f)
            };
            if stop {
                return true;
            }
        }
        false
    }
}

fn encode_entry(slot: Slot) -> u64 {
    slot.to_word()
}

fn decode_entry(entry: u64) -> Option<Slot> {
    Slot::from_word(entry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ic_stable_structures::VectorMemory;

    #[test]
    fn slots_hold_bodies_and_reuse_freed_ones() {
        let mut arena = PropertyArena::init(VectorMemory::default());
        let small = arena.put(b"abcdefgh");
        let large = arena.put(&[7; 5000]);
        assert_eq!(arena.read(small), b"abcdefgh");
        assert_eq!(arena.read(large), vec![7; 5000]);
        // A body that keeps its class stays in its slot.
        let small_again = arena.replace(small, b"abcdefghij");
        assert_eq!(small_again, small);
        assert_eq!(arena.read(small_again), b"abcdefghij");
        // One that leaves it frees the slot, which the next body of that class reuses.
        let moved = arena.replace(small_again, &[1; 100]);
        assert_ne!(moved, small);
        let reused = arena.put(b"xyzxyzxy");
        assert_eq!(reused, small);
        assert_eq!(arena.read(moved), vec![1; 100]);
        assert_eq!(arena.read(large), vec![7; 5000]);
        // Reopening keeps the bump offset and the free lists.
        let memory = arena.into_memory();
        let mut reopened = PropertyArena::init(memory);
        assert_eq!(reopened.read(reused), b"xyzxyzxy");
        let fresh = reopened.put(b"zzzzzzzz");
        assert_ne!(fresh, reused);
    }

    #[test]
    fn a_word_holds_a_body_of_up_to_seven_bytes() {
        let mut arena = PropertyArena::init(VectorMemory::default());
        let bump = arena.read_u64(BUMP_AT);
        for len in 0..=HELD_MAX {
            let body: Vec<u8> = (0..len as u8).map(|b| b.wrapping_mul(37) | 1).collect();
            let held = arena.put(&body);
            assert_ne!(held.to_word(), 0);
            assert_eq!(arena.read(held), body);
            assert_eq!(Slot::from_word(held.to_word()), Some(held));
            // Zero bytes are kept too: the length is in the word.
            let zeros = vec![0; len];
            let held_zeros = arena.put(&zeros);
            assert_eq!(arena.read(held_zeros), zeros);
            arena.free(held);
        }
        assert_eq!(arena.read_u64(BUMP_AT), bump, "held bodies take no memory");
        // A held body that grows moves to a slot, and one that shrinks back is held again,
        // freeing the slot.
        let held = arena.put(b"1234567");
        let stored = arena.replace(held, b"12345678");
        assert!(stored.held_body().is_none());
        assert_eq!(arena.read(stored), b"12345678");
        let held_again = arena.replace(stored, b"1234");
        assert_eq!(arena.read(held_again), b"1234");
        assert_eq!(arena.put(b"abcdefgh"), stored, "the freed slot is reused");
        // In the tree's encoding as well.
        assert_eq!(Slot::from_bytes(held_again.to_bytes()), held_again);
    }

    #[test]
    fn the_table_finds_set_slots_and_walks_them_in_order() {
        let mut arena = PropertyArena::init(VectorMemory::default());
        let ids = [0u32, 1, 511, 512, 70_000, (1 << 18) - 1, 1 << 18, u32::MAX];
        let mut model = std::collections::BTreeMap::new();
        for (n, &id) in ids.iter().enumerate() {
            let slot = arena.put(&vec![n as u8; n + 1]);
            arena.table_set(id, Some(slot));
            model.insert(id, slot);
        }
        assert_eq!(arena.table_len(), model.len() as u64);
        for from in [
            0,
            1,
            2,
            511,
            512,
            513,
            70_000,
            70_001,
            1 << 18,
            1 << 27,
            u32::MAX - 1,
            u32::MAX,
        ] {
            let mut walked = Vec::new();
            arena.table_walk(from, |id, slot| {
                walked.push((id, slot));
                false
            });
            let want: Vec<_> = model.range(from..).map(|(&id, &slot)| (id, slot)).collect();
            assert_eq!(walked, want, "walk from {from}");
        }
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
        assert_eq!(class_bytes(0), 16);
        assert_eq!(class_bytes(CLASSES as u8 - 1), 1 << MAX_SLOT_SHIFT);
        assert_eq!(class_for(0), 0);
        assert_eq!(class_for(15), 0);
        assert_eq!(class_for(16), 1);
        // Each body takes the smallest class that fits it and its length.
        for len in 0..70_000usize {
            let class = class_for(len);
            let need = (len + len_bytes(len)) as u64;
            assert!(class_bytes(class) >= need, "{len} fits");
            assert!(
                class == 0 || class_bytes(class - 1) < need,
                "{len} smallest"
            );
        }
        for class in 1..CLASSES as u8 {
            assert!(class_bytes(class) > class_bytes(class - 1));
            assert!(class_bytes(class) * 4 <= class_bytes(class - 1) * 5);
        }
    }
}
