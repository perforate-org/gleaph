//! Fixed-size block allocator over the whole memory.
//!
//! Memory is a run of 64 KiB blocks. Block 0 is the superblock; every other block below the high
//! water mark is either free or owned by exactly one structure. Free blocks form a stack threaded
//! through their first word. Allocation pops the stack or raises the high water mark (growing
//! memory by one block); freeing pushes. Both are O(1).
//!
//! [`Blocks::wf`] is the allocator's invariant. Every operation keeps it and leaves the words of
//! every owned block untouched, so structures that own blocks can rely on their contents across
//! allocator calls ([`Blocks::unchanged_owned`]).

use crate::mem::{Mem, PAGE_WORDS};
use vstd::prelude::*;

verus! {

/// Words per block: one 64 KiB stable-memory page, so memory grows a block at a time.
pub const BLOCK_WORDS: u64 = PAGE_WORDS;

/// Highest block count the allocator hands out (1 TiB of memory).
pub const MAX_BLOCKS: u32 = 0x0100_0000;

/// End of the free stack.
pub const NIL: u32 = 0xFFFF_FFFF;

/// Superblock word holding the high water mark.
pub const SB_HIGH_WATER: u64 = 0;

/// Superblock word holding the top of the free stack.
pub const SB_FREE_HEAD: u64 = 1;

/// Superblock word holding the free stack's depth.
pub const SB_FREE_LEN: u64 = 2;

/// First word of block `b`.
pub open spec fn base(b: u32) -> int {
    b as int * BLOCK_WORDS as int
}

/// The block holding word `w`.
pub open spec fn block_of(w: int) -> int {
    w / BLOCK_WORDS as int
}

proof fn lemma_block_of_base(b: u32, k: int)
    requires
        0 <= k < BLOCK_WORDS,
    ensures
        block_of(base(b) + k) == b as int,
{
    assert((b as int * 16384 + k) / 16384 == b as int) by (nonlinear_arith)
        requires
            0 <= k < 16384,
    ;
}

/// Blocks below `b` end at or before `b`'s first word.
pub proof fn lemma_base_monotone(a: u32, b: u32)
    requires
        a < b,
    ensures
        base(a) + BLOCK_WORDS <= base(b),
{
    assert(a as int * 16384 + 16384 <= b as int * 16384) by (nonlinear_arith)
        requires
            a < b,
    ;
}

/// The allocator's state, mirroring the superblock's words.
pub struct Blocks {
    /// Blocks ever handed out, counting the superblock.
    pub high_water: u32,
    /// Top of the free stack, or [`NIL`] when it is empty.
    pub free_head: u32,
    /// Depth of the free stack.
    pub free_len: u32,
    /// The free stack, top first.
    pub free: Ghost<Seq<u32>>,
}

impl Blocks {
    /// The allocator's invariant over memory `words`: the superblock mirrors this state, the free
    /// stack holds distinct blocks below the high water mark, and the memory ends at that mark.
    pub open spec fn wf(&self, words: Seq<u32>) -> bool {
        let free = self.free@;
        &&& 1 <= self.high_water <= MAX_BLOCKS
        &&& words.len() == base(self.high_water)
        &&& words[SB_HIGH_WATER as int] == self.high_water
        &&& words[SB_FREE_HEAD as int] == self.free_head
        &&& words[SB_FREE_LEN as int] == self.free_len
        &&& free.len() == self.free_len
        &&& self.free_head == if free.len() == 0 {
            NIL
        } else {
            free[0]
        }
        &&& forall|i: int| #![trigger free[i]] 0 <= i < free.len() ==> 1 <= free[i] < self.high_water
        &&& forall|i: int, j: int|
            #![trigger free[i], free[j]]
            0 <= i < j < free.len() ==> free[i] != free[j]
        &&& forall|i: int|
            #![trigger free[i]]
            0 <= i < free.len() ==> words[base(free[i])] == if i + 1 < free.len() {
                free[i + 1]
            } else {
                NIL
            }
    }

    /// `b` belongs to some structure (neither the superblock nor free).
    pub open spec fn owned(&self, b: u32) -> bool {
        1 <= b < self.high_water && !self.free@.contains(b)
    }

    /// Every word of every block `self` owns is the same in `before` and `after`.
    pub open spec fn unchanged_owned(&self, before: Seq<u32>, after: Seq<u32>) -> bool {
        forall|b: u32, k: int|
            #![trigger self.owned(b), after[base(b) + k]]
            self.owned(b) && 0 <= k < BLOCK_WORDS ==> after[base(b) + k] == before[base(b) + k]
    }

    /// Formats empty memory: a lone superblock and no free blocks.
    pub fn format<M: Mem>(m: &mut M) -> (r: Option<Self>)
        requires
            old(m).words().len() == 0,
        ensures
            r is Some ==> r->0.wf(final(m).words()) && forall|b: u32| !r->0.owned(b),
    {
        if !m.grow_page() {
            return None;
        }
        m.write(SB_HIGH_WATER, 1);
        m.write(SB_FREE_HEAD, NIL);
        m.write(SB_FREE_LEN, 0);
        Some(Blocks { high_water: 1, free_head: NIL, free_len: 0, free: Ghost(Seq::empty()) })
    }

    /// Reopens a formatted memory at the start of a message.
    ///
    /// Trusted: the invariant held when the previous message committed. Every operation here
    /// keeps it, and a trapped message leaves no writes behind, so it holds at every commit.
    pub fn open<M: Mem>(m: &M) -> (r: Self)
        requires
            m.words().len() >= BLOCK_WORDS,
        ensures
            r.wf(m.words()),
    {
        let high_water = m.read(SB_HIGH_WATER);
        let free_head = m.read(SB_FREE_HEAD);
        let free_len = m.read(SB_FREE_LEN);
        let free: Ghost<Seq<u32>> = Ghost(arbitrary());
        let r = Blocks { high_water, free_head, free_len, free };
        proof {
            assume(r.wf(m.words()));
        }
        r
    }

    /// Takes a block for the caller to own. `None` when memory cannot grow.
    pub fn alloc<M: Mem>(&mut self, m: &mut M) -> (r: Option<u32>)
        requires
            old(self).wf(old(m).words()),
        ensures
            final(self).wf(final(m).words()),
            old(self).unchanged_owned(old(m).words(), final(m).words()),
            r is Some ==> !old(self).owned(r->0) && final(self).owned(r->0),
            r is Some ==> forall|b: u32| b != r->0 ==> final(self).owned(b) == old(self).owned(b),
            r is None ==> forall|b: u32| final(self).owned(b) == old(self).owned(b),
            final(self).high_water >= old(self).high_water,
    {
        let ghost before = m.words();
        let ghost old_free = self.free@;
        if self.free_len > 0 {
            let b = self.free_head;
            proof {
                assert(old_free[0] == b);
                assert(1 <= b < self.high_water);
                lemma_base_monotone(b, self.high_water);
            }
            let next = m.read(u64::from(b) * BLOCK_WORDS);
            self.free_head = next;
            self.free_len -= 1;
            self.free = Ghost(old_free.drop_first());
            self.write_superblock(m);
            proof {
                let free = self.free@;
                assert forall|i: int| #![trigger free[i]] 0 <= i < free.len() implies m.words()[base(
                    free[i],
                )] == if i + 1 < free.len() {
                    free[i + 1]
                } else {
                    NIL
                } by {
                    assert(free[i] == old_free[i + 1]);
                    assert(1 <= free[i]);
                    lemma_base_monotone(0, free[i]);
                }
                assert forall|x: u32| x != b implies self.owned(x) == old(self).owned(x) by {
                    if old_free.contains(x) {
                        let k = choose|k: int| 0 <= k < old_free.len() && old_free[k] == x;
                        assert(k != 0);
                        assert(self.free@[k - 1] == x);
                    }
                    if self.free@.contains(x) {
                        let k = choose|k: int| 0 <= k < self.free@.len() && self.free@[k] == x;
                        assert(old_free[k + 1] == x);
                    }
                }
                assert(!self.free@.contains(b)) by {
                    if self.free@.contains(b) {
                        let k = choose|k: int| 0 <= k < self.free@.len() && self.free@[k] == b;
                        assert(old_free[k + 1] == b && old_free[0] == b);
                    }
                }
                self.lemma_superblock_write_keeps_owned(before, m.words());
            }
            return Some(b);
        }
        if self.high_water >= MAX_BLOCKS {
            return None;
        }
        let b = self.high_water;
        // Memory ends exactly at the high water mark, so the new block is one new page.
        if !m.grow_page() {
            return None;
        }
        proof {
            assert forall|w: int| #![trigger m.words()[w]] 0 <= w < before.len() implies m.words()[w]
                == before[w] by {
                assert(m.words().subrange(0, before.len() as int)[w] == before[w]);
            }
            assert(b as int * 16384 + 16384 == (b as int + 1) * 16384) by (nonlinear_arith);
            assert(((b + 1) as u32) as int == b as int + 1);
        }
        let ghost grown = m.words();
        self.high_water = b + 1;
        self.write_superblock(m);
        proof {
            let free = self.free@;
            assert(free.len() == 0);
            assert(!free.contains(b));
            assert forall|x: u32| x != b implies self.owned(x) == old(self).owned(x) by {}
            assert forall|x: u32, k: int|
                #![trigger old(self).owned(x), m.words()[base(x) + k]]
                old(self).owned(x) && 0 <= k < BLOCK_WORDS implies m.words()[base(x) + k]
                == before[base(x) + k] by {
                lemma_base_monotone(0, x);
                lemma_base_monotone(x, b);
                assert(grown[base(x) + k] == before[base(x) + k]);
            }
        }
        Some(b)
    }

    /// Returns an owned block to the free stack. The block's contents are not preserved.
    pub fn free<M: Mem>(&mut self, m: &mut M, b: u32)
        requires
            old(self).wf(old(m).words()),
            old(self).owned(b),
        ensures
            final(self).wf(final(m).words()),
            !final(self).owned(b),
            forall|x: u32| x != b ==> final(self).owned(x) == old(self).owned(x),
            forall|x: u32, k: int|
                #![trigger final(self).owned(x), final(m).words()[base(x) + k]]
                final(self).owned(x) && 0 <= k < BLOCK_WORDS ==> final(m).words()[base(x) + k] == old(
                    m,
                ).words()[base(x) + k],
    {
        let ghost before = m.words();
        let ghost old_free = self.free@;
        proof {
            lemma_base_monotone(b, self.high_water);
        }
        m.write(u64::from(b) * BLOCK_WORDS, self.free_head);
        proof {
            // The free stack holds distinct blocks in 1..high_water, so it cannot overflow.
            lemma_distinct_bounded_len(old_free, self.high_water);
        }
        self.free_head = b;
        self.free_len += 1;
        self.free = Ghost(seq![b].add(old_free));
        self.write_superblock(m);
        proof {
            Self::lemma_push(*old(self), *self, b, before, m.words());
        }
    }

    /// The state after pushing `b` onto the free stack is well formed, and owners other than `b`
    /// keep their blocks and their words.
    #[verifier::spinoff_prover]
    #[verifier::rlimit(40)]
    proof fn lemma_push(prev: Self, next: Self, b: u32, before: Seq<u32>, after: Seq<u32>)
        requires
            prev.wf(before),
            prev.owned(b),
            prev.free@.len() < MAX_BLOCKS,
            next.high_water == prev.high_water,
            next.free_head == b,
            next.free_len == prev.free_len + 1,
            next.free@ == seq![b].add(prev.free@),
            after == before.update(base(b), prev.free_head).update(
                SB_HIGH_WATER as int,
                next.high_water,
            ).update(SB_FREE_HEAD as int, next.free_head).update(SB_FREE_LEN as int, next.free_len),
        ensures
            next.wf(after),
            !next.owned(b),
            forall|x: u32| x != b ==> next.owned(x) == prev.owned(x),
            forall|x: u32, k: int|
                #![trigger next.owned(x), after[base(x) + k]]
                next.owned(x) && 0 <= k < BLOCK_WORDS ==> after[base(x) + k] == before[base(x) + k],
    {
        let old_free = prev.free@;
        let free = next.free@;
        lemma_base_monotone(b, prev.high_water);
        lemma_base_monotone(0, b);
        assert(free[0] == b);
        assert forall|i: int| #![trigger free[i]] 0 <= i < free.len() implies 1 <= free[i]
            < next.high_water by {
            if i > 0 {
                assert(free[i] == old_free[i - 1]);
            }
        }
        assert forall|i: int, j: int|
            #![trigger free[i], free[j]]
            0 <= i < j < free.len() implies free[i] != free[j] by {
            if i == 0 {
                assert(free[j] == old_free[j - 1]);
                assert(old_free.contains(free[j]));
            } else {
                assert(free[i] == old_free[i - 1] && free[j] == old_free[j - 1]);
            }
        }
        assert forall|i: int| #![trigger free[i]] 0 <= i < free.len() implies after[base(free[i])]
            == if i + 1 < free.len() {
            free[i + 1]
        } else {
            NIL
        } by {
            lemma_base_monotone(0, free[i]);
            if i > 0 {
                assert(free[i] == old_free[i - 1]);
                assert(free[i] != b) by {
                    assert(old_free.contains(free[i]));
                }
                lemma_distinct_base(free[i], b, 0, 0);
            }
        }
        assert forall|x: u32| x != b implies next.owned(x) == prev.owned(x) by {
            if old_free.contains(x) {
                let k = choose|k: int| 0 <= k < old_free.len() && old_free[k] == x;
                assert(free[k + 1] == x);
            }
            if free.contains(x) {
                let k = choose|k: int| 0 <= k < free.len() && free[k] == x;
                assert(k != 0);
                assert(old_free[k - 1] == x);
            }
        }
        assert forall|x: u32, k: int|
            #![trigger next.owned(x), after[base(x) + k]]
            next.owned(x) && 0 <= k < BLOCK_WORDS implies after[base(x) + k] == before[base(x)
            + k] by {
            lemma_base_monotone(0, x);
            lemma_distinct_base(x, b, k, 0);
        }
    }

    /// Persists the three superblock words.
    fn write_superblock<M: Mem>(&self, m: &mut M)
        requires
            old(m).words().len() >= BLOCK_WORDS,
        ensures
            final(m).words() == old(m).words().update(SB_HIGH_WATER as int, self.high_water).update(
                SB_FREE_HEAD as int,
                self.free_head,
            ).update(SB_FREE_LEN as int, self.free_len),
    {
        m.write(SB_HIGH_WATER, self.high_water);
        m.write(SB_FREE_HEAD, self.free_head);
        m.write(SB_FREE_LEN, self.free_len);
    }

    /// Superblock writes touch block 0 only, which nobody owns.
    proof fn lemma_superblock_write_keeps_owned(&self, before: Seq<u32>, after: Seq<u32>)
        requires
            before.len() == after.len(),
            forall|w: int| BLOCK_WORDS <= w < before.len() ==> after[w] == before[w],
        ensures
            forall|b: u32, k: int|
                #![trigger after[base(b) + k]]
                1 <= b && 0 <= k < BLOCK_WORDS && base(b) + k < before.len() ==> after[base(b) + k]
                    == before[base(b) + k],
    {
        assert forall|b: u32, k: int|
            #![trigger after[base(b) + k]]
            1 <= b && 0 <= k < BLOCK_WORDS && base(b) + k < before.len() implies after[base(b) + k]
            == before[base(b) + k] by {
            lemma_base_monotone(0, b);
        }
    }

    /// Writes one word inside a block the caller owns; the allocator's state is unaffected.
    pub fn write_owned<M: Mem>(&self, m: &mut M, b: u32, k: u64, v: u32)
        requires
            self.wf(old(m).words()),
            self.owned(b),
            k < BLOCK_WORDS,
        ensures
            self.wf(final(m).words()),
            final(m).words() == old(m).words().update(base(b) + k, v),
    {
        proof {
            lemma_base_monotone(b, self.high_water);
        }
        let ghost before = m.words();
        m.write(u64::from(b) * BLOCK_WORDS + k, v);
        proof {
            let free = self.free@;
            assert forall|i: int| #![trigger free[i]] 0 <= i < free.len() implies m.words()[base(
                free[i],
            )] == before[base(free[i])] by {
                assert(free[i] != b) by {
                    assert(free.contains(free[i]));
                }
                lemma_distinct_base(free[i], b, 0, k as int);
                lemma_base_monotone(0, free[i]);
            }
            lemma_base_monotone(0, b);
        }
    }

    /// Writes `src` as consecutive words inside a block the caller owns, starting at word `k`.
    pub fn write_words_owned<M: Mem>(&self, m: &mut M, b: u32, k: u64, src: &[u32])
        requires
            self.wf(old(m).words()),
            self.owned(b),
            k + src@.len() <= BLOCK_WORDS,
        ensures
            self.wf(final(m).words()),
            final(m).words().len() == old(m).words().len(),
            forall|x: int|
                0 <= x < old(m).words().len() ==> #[trigger] final(m).words()[x] == if base(b) + k <= x
                    < base(b) + k + src@.len() {
                    src@[x - base(b) - k]
                } else {
                    old(m).words()[x]
                },
    {
        proof {
            lemma_base_monotone(b, self.high_water);
        }
        let ghost before = m.words();
        m.write_words(u64::from(b) * BLOCK_WORDS + k, src);
        proof {
            lemma_splice(before, base(b) + k, src@, m.words());
            self.lemma_wf_block_write(before, m.words(), b);
        }
    }

    /// Changing only words of an owned block keeps the allocator well formed.
    proof fn lemma_wf_block_write(&self, before: Seq<u32>, after: Seq<u32>, b: u32)
        requires
            self.wf(before),
            self.owned(b),
            after.len() == before.len(),
            forall|x: int|
                0 <= x < before.len() && !(base(b) <= x < base(b) + BLOCK_WORDS) ==> #[trigger] after[x]
                    == before[x],
        ensures
            self.wf(after),
    {
        lemma_base_monotone(0, b);
        let free = self.free@;
        assert forall|i: int| #![trigger free[i]] 0 <= i < free.len() implies after[base(free[i])]
            == before[base(free[i])] by {
            assert(free[i] != b) by {
                assert(free.contains(free[i]));
            }
            lemma_base_monotone(0, free[i]);
            if free[i] < b {
                lemma_base_monotone(free[i], b);
            } else {
                lemma_base_monotone(b, free[i]);
            }
        }
    }

    /// Reads `dst.len()` consecutive words inside a block below the high water mark.
    pub fn read_words_block<M: Mem>(&self, m: &M, b: u32, k: u64, dst: &mut [u32])
        requires
            self.wf(m.words()),
            1 <= b < self.high_water,
            k + old(dst)@.len() <= BLOCK_WORDS,
        ensures
            final(dst)@ == m.words().subrange(base(b) + k, base(b) + k + old(dst)@.len()),
    {
        proof {
            lemma_base_monotone(b, self.high_water);
        }
        m.read_words_into(u64::from(b) * BLOCK_WORDS + k, dst);
    }

    /// Reads one word inside a block below the high water mark.
    pub fn read_block<M: Mem>(&self, m: &M, b: u32, k: u64) -> (r: u32)
        requires
            self.wf(m.words()),
            1 <= b < self.high_water,
            k < BLOCK_WORDS,
        ensures
            r == m.words()[base(b) + k],
    {
        proof {
            lemma_base_monotone(b, self.high_water);
        }
        m.read(u64::from(b) * BLOCK_WORDS + k)
    }
}

/// A splice changes exactly the spliced range.
pub proof fn lemma_splice(before: Seq<u32>, lo: int, src: Seq<u32>, after: Seq<u32>)
    requires
        0 <= lo,
        lo + src.len() <= before.len(),
        after == before.subrange(0, lo) + src + before.subrange(lo + src.len(), before.len() as int),
    ensures
        after.len() == before.len(),
        forall|x: int|
            0 <= x < before.len() ==> #[trigger] after[x] == if lo <= x < lo + src.len() {
                src[x - lo]
            } else {
                before[x]
            },
{
    assert forall|x: int| 0 <= x < before.len() implies #[trigger] after[x] == if lo <= x < lo
        + src.len() {
        src[x - lo]
    } else {
        before[x]
    } by {
        if x < lo {
            assert(after[x] == before.subrange(0, lo)[x]);
        } else if x >= lo + src.len() {
            assert(after[x] == before.subrange(lo + src.len(), before.len() as int)[x - lo - src.len()]);
        }
    }
}

/// Words of distinct blocks never overlap.
pub proof fn lemma_distinct_base(a: u32, b: u32, k: int, j: int)
    requires
        a != b,
        0 <= k < BLOCK_WORDS,
        0 <= j < BLOCK_WORDS,
    ensures
        base(a) + k != base(b) + j,
{
    lemma_block_of_base(a, k);
    lemma_block_of_base(b, j);
}

/// A sequence of distinct values in `1..hi` has fewer than `hi` entries.
proof fn lemma_distinct_bounded_len(s: Seq<u32>, hi: u32)
    requires
        hi >= 1,
        forall|i: int| #![trigger s[i]] 0 <= i < s.len() ==> 1 <= s[i] < hi,
        forall|i: int, j: int| #![trigger s[i], s[j]] 0 <= i < j < s.len() ==> s[i] != s[j],
    ensures
        s.len() < hi,
{
    let set = s.to_set();
    assert(s.no_duplicates()) by {
        assert forall|i: int, j: int| 0 <= i < s.len() && 0 <= j < s.len() && i != j implies s[i]
            != s[j] by {
            if i < j {
            } else {
                assert(s[j] != s[i]);
            }
        }
    }
    s.unique_seq_to_set();
    let range = Set::<u32>::range(1, hi);
    vstd::set_lib::range_set_properties::<u32>(1, hi);
    assert(set.subset_of(range)) by {
        assert forall|x: u32| set.contains(x) implies range.contains(x) by {
            let i = choose|i: int| 0 <= i < s.len() && s[i] == x;
        }
    }
    vstd::set_lib::lemma_len_subset(set, range);
    assert(range.len() == hi - 1);
}

} // verus!

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mem::VecMem;
    use std::collections::BTreeSet;

    #[test]
    fn alloc_reuses_freed_blocks_last_in_first_out() {
        let mut m = VecMem::new();
        let mut blocks = Blocks::format(&mut m).expect("format");
        let a = blocks.alloc(&mut m).expect("a");
        let b = blocks.alloc(&mut m).expect("b");
        assert_eq!((a, b), (1, 2));
        blocks.free(&mut m, a);
        blocks.free(&mut m, b);
        assert_eq!(blocks.alloc(&mut m), Some(b));
        assert_eq!(blocks.alloc(&mut m), Some(a));
        assert_eq!(blocks.alloc(&mut m), Some(3));
        assert_eq!(m.words.len() as u64, 4 * BLOCK_WORDS);
    }

    #[test]
    fn reopen_sees_the_persisted_free_stack() {
        let mut m = VecMem::new();
        let mut blocks = Blocks::format(&mut m).expect("format");
        let taken: Vec<u32> = (0..5)
            .map(|_| blocks.alloc(&mut m).expect("alloc"))
            .collect();
        blocks.free(&mut m, taken[1]);
        blocks.free(&mut m, taken[3]);
        let mut reopened = Blocks::open(&m);
        assert_eq!(reopened.high_water, 6);
        assert_eq!(reopened.alloc(&mut m), Some(taken[3]));
        assert_eq!(reopened.alloc(&mut m), Some(taken[1]));
        assert_eq!(reopened.alloc(&mut m), Some(6));
    }

    #[test]
    fn owned_words_survive_allocator_traffic() {
        let mut m = VecMem::new();
        let mut blocks = Blocks::format(&mut m).expect("format");
        let mut owned = BTreeSet::new();
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        for _ in 0..400 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            if seed % 3 != 0 || owned.is_empty() {
                let b = blocks.alloc(&mut m).expect("alloc");
                assert!(owned.insert(b), "block {b} handed out twice");
                for k in [0, 1, BLOCK_WORDS - 1] {
                    blocks.write_owned(&mut m, b, k, b ^ (k as u32));
                }
            } else {
                let b = *owned.iter().nth((seed as usize) % owned.len()).unwrap();
                owned.remove(&b);
                blocks.free(&mut m, b);
            }
            for &b in &owned {
                for k in [0, 1, BLOCK_WORDS - 1] {
                    assert_eq!(blocks.read_block(&m, b, k), b ^ (k as u32));
                }
            }
        }
    }
}
