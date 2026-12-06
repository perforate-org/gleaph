//! One hash bucket: an owned block split into fixed lines of subject entries.
//!
//! A bucket block holds a two-word header and [`LINES`] lines. A line is a count word followed by
//! [`CAP`] key slots (three words each) and [`CAP`] value slots (four words each), so the keys of a
//! line are contiguous. Entries `0..count` are live and unordered; removal moves the last entry into
//! the hole. The table above chooses, per key, which lines may hold it.
//!
//! Everything here is proved against [`line`], the abstract content of a line, read from the
//! block's words ([`bw`]). Each operation changes only the line it names.

use crate::blocks::{BLOCK_WORDS, Blocks};
#[cfg(verus_keep_ghost)]
use crate::blocks::{base, lemma_base_monotone, lemma_distinct_base};
use crate::mem::Mem;
use vstd::prelude::*;

verus! {

/// Entries per line.
pub const CAP: u64 = 32;

/// Words per line: the count, `CAP` three-word keys, `CAP` four-word values.
pub const LINE_WORDS: u64 = 225;

/// Header words at the start of a bucket block.
pub const HDR_WORDS: u64 = 2;

/// Lines per bucket block (`HDR_WORDS + LINES * LINE_WORDS <= BLOCK_WORDS`).
pub const LINES: u64 = 72;

/// Offset of the first value word within a line.
pub const VALS_OFF: u64 = 97;

/// Words of one stored key.
pub const KEY_WORDS: u64 = 3;

/// A subject within one index: one passage of a vertex, by the vertex's shard and shard-local id.
/// A vertex embedded as one vector has passage 0 only.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct Key {
    /// Shard the subject's vertex lives on.
    pub shard: u32,
    /// Vertex id local to that shard.
    pub vertex: u32,
    /// Passage of the vertex, from 0.
    pub passage: u32,
}

/// What the table records for a subject: the clock stamp and where its row lives
/// (`part == DELETED` marks a deleted clock with no row).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Val {
    /// Stamp of the newest operation seen for the subject.
    pub stamp: u64,
    /// Partition holding the subject's live row, or [`DELETED`].
    pub part: u32,
    /// Row of that partition holding the subject's row; 0 for a deleted clock.
    pub slot: u32,
}

/// `Val::part` of a deleted clock.
pub const DELETED: u32 = 0xFFFF_FFFF;

/// One subject's entry in a bucket line.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Entry {
    /// The subject.
    pub key: Key,
    /// What the table records for it.
    pub val: Val,
}

/// The words of block `b`.
pub open spec fn bw(words: Seq<u32>, b: u32) -> Seq<u32> {
    words.subrange(base(b), base(b) + BLOCK_WORDS)
}

/// First word of line `l`.
pub open spec fn lb(l: int) -> int {
    HDR_WORDS + l * LINE_WORDS
}

/// Key of entry `j` in line `l` of block contents `s`.
pub open spec fn key_at(s: Seq<u32>, l: int, j: int) -> Key {
    Key { shard: s[lb(l) + 1 + 3 * j], vertex: s[lb(l) + 2 + 3 * j], passage: s[lb(l) + 3 + 3 * j] }
}

/// The `u64` whose low word is `lo` and high word is `hi`.
pub open spec fn join_u64(lo: u32, hi: u32) -> u64 {
    (lo as u64) | ((hi as u64) << 32u64)
}

/// Value of entry `j` in line `l` of block contents `s`; the stamp is stored low word first.
pub open spec fn val_at(s: Seq<u32>, l: int, j: int) -> Val {
    let v = lb(l) + VALS_OFF + 4 * j;
    Val { stamp: join_u64(s[v], s[v + 1]), part: s[v + 2], slot: s[v + 3] }
}

/// The live entries of line `l` of block contents `s`.
pub open spec fn line(s: Seq<u32>, l: int) -> Seq<Entry> {
    Seq::new(
        s[lb(l)] as nat,
        |j: int| Entry { key: key_at(s, l, j), val: val_at(s, l, j) },
    )
}

/// Block contents with every line's count within capacity.
pub open spec fn lines_wf(s: Seq<u32>) -> bool {
    &&& s.len() == BLOCK_WORDS
    &&& forall|l: int| #![trigger s[lb(l)]] 0 <= l < LINES ==> s[lb(l)] <= CAP
}

/// Word `o` of block contents belongs to line `l`.
pub open spec fn in_line(o: int, l: int) -> bool {
    lb(l) <= o < lb(l) + LINE_WORDS
}

/// Line ranges are disjoint, in the block, and above the header.
pub proof fn lemma_line_range(l: int, k: int)
    requires
        0 <= l < LINES,
        0 <= k < LINE_WORDS,
    ensures
        HDR_WORDS <= lb(l) + k < BLOCK_WORDS,
        forall|l2: int| 0 <= l2 < LINES && l2 != l ==> !#[trigger] in_line(lb(l) + k, l2),
{
    assert(HDR_WORDS + l * 225 + k < 16384) by (nonlinear_arith)
        requires
            0 <= l < 72,
            0 <= k < 225,
    ;
    assert(0 <= l * 225) by (nonlinear_arith)
        requires
            0 <= l,
    ;
    assert forall|l2: int| 0 <= l2 < LINES && l2 != l implies !#[trigger] in_line(lb(l) + k, l2) by {
        if l2 < l {
            assert(l2 * 225 + 225 <= l * 225) by (nonlinear_arith)
                requires
                    l2 < l,
            ;
        } else {
            assert(l * 225 + 225 <= l2 * 225) by (nonlinear_arith)
                requires
                    l < l2,
            ;
        }
    }
}

/// Writing a word outside line `l` leaves line `l` unchanged.
pub proof fn lemma_line_frame(s: Seq<u32>, o: int, v: u32, l: int)
    requires
        s.len() == BLOCK_WORDS,
        0 <= o < BLOCK_WORDS,
        0 <= l < LINES,
        s[lb(l)] <= CAP,
        !in_line(o, l),
    ensures
        line(s.update(o, v), l) == line(s, l),
{
    let t = s.update(o, v);
    lemma_line_range(l, 0);
    assert(t[lb(l)] == s[lb(l)]);
    assert forall|j: int| 0 <= j < line(s, l).len() implies #[trigger] line(t, l)[j] == line(
        s,
        l,
    )[j] by {
        let v0 = lb(l) + VALS_OFF + 4 * j;
        lemma_line_range(l, VALS_OFF + 4 * j + 3);
        assert(o != lb(l) + 1 + 3 * j && o != lb(l) + 2 + 3 * j && o != lb(l) + 3 + 3 * j);
        assert(o != v0 && o != v0 + 1 && o != v0 + 2 && o != v0 + 3);
    }
    assert(line(t, l) =~= line(s, l));
}

/// Words outside line `l` agree, so every other line is unchanged.
pub proof fn lemma_lines_frame(s: Seq<u32>, t: Seq<u32>, l: int)
    requires
        s.len() == BLOCK_WORDS,
        t.len() == BLOCK_WORDS,
        0 <= l < LINES,
        forall|o: int| 0 <= o < BLOCK_WORDS && !in_line(o, l) ==> #[trigger] t[o] == s[o],
    ensures
        forall|l2: int|
            #![trigger line(t, l2)]
            0 <= l2 < LINES && l2 != l && s[lb(l2)] <= CAP ==> line(t, l2) == line(s, l2),
        t[0] == s[0] && t[1] == s[1],
{
    lemma_line_range(l, 0);
    assert forall|l2: int|
        #![trigger line(t, l2)]
        0 <= l2 < LINES && l2 != l && s[lb(l2)] <= CAP implies line(t, l2) == line(s, l2) by {
        lemma_line_range(l2, 0);
        assert forall|k: int| 0 <= k < LINE_WORDS implies #[trigger] t[lb(l2) + k] == s[lb(l2) + k] by {
            lemma_line_range(l2, k);
        }
        assert(t[lb(l2)] == s[lb(l2)]);
        assert forall|j: int| 0 <= j < line(s, l2).len() implies #[trigger] line(t, l2)[j] == line(
            s,
            l2,
        )[j] by {
            let v0 = VALS_OFF + 4 * j;
            assert(t[lb(l2) + (1 + 3 * j)] == s[lb(l2) + (1 + 3 * j)]);
            assert(t[lb(l2) + (2 + 3 * j)] == s[lb(l2) + (2 + 3 * j)]);
            assert(t[lb(l2) + (3 + 3 * j)] == s[lb(l2) + (3 + 3 * j)]);
            assert(t[lb(l2) + v0] == s[lb(l2) + v0]);
            assert(t[lb(l2) + (v0 + 1)] == s[lb(l2) + (v0 + 1)]);
            assert(t[lb(l2) + (v0 + 2)] == s[lb(l2) + (v0 + 2)]);
            assert(t[lb(l2) + (v0 + 3)] == s[lb(l2) + (v0 + 3)]);
        }
        assert(line(t, l2) =~= line(s, l2));
    }
}

/// Word `k` of block `b` is word `base(b) + k` of memory.
pub proof fn lemma_bw_index(words: Seq<u32>, b: u32, k: int)
    requires
        0 <= k < BLOCK_WORDS,
        base(b) + BLOCK_WORDS <= words.len(),
    ensures
        bw(words, b)[k] == words[base(b) + k],
{
}

/// The allocator's frame, stated per block: an owned block's words are unchanged.
pub proof fn lemma_bw_unchanged(blocks: Blocks, before: Seq<u32>, after: Seq<u32>, c: u32)
    requires
        before.len() == base(blocks.high_water),
        after.len() >= before.len(),
        blocks.owned(c),
        blocks.unchanged_owned(before, after),
    ensures
        bw(after, c) == bw(before, c),
{
    lemma_base_monotone(c, blocks.high_water);
    assert forall|i: int| 0 <= i < BLOCK_WORDS implies #[trigger] bw(after, c)[i] == bw(before, c)[i] by {
        assert(after[base(c) + i] == before[base(c) + i]);
    }
    assert(bw(after, c) =~= bw(before, c));
}

/// Reads and writes of one block, framed against every other block the allocator owns.
pub struct BlockIo;

impl BlockIo {
    /// Reads word `k` of owned block `b`.
    pub fn read<M: Mem>(blocks: &Blocks, m: &M, b: u32, k: u64) -> (r: u32)
        requires
            blocks.wf(m.words()),
            blocks.owned(b),
            k < BLOCK_WORDS,
        ensures
            r == bw(m.words(), b)[k as int],
    {
        proof {
            lemma_base_monotone(b, blocks.high_water);
            lemma_bw_index(m.words(), b, k as int);
        }
        blocks.read_block(m, b, k)
    }

    /// Writes `v` to word `k` of owned block `b`; every other owned block keeps its words.
    pub fn write<M: Mem>(blocks: &Blocks, m: &mut M, b: u32, k: u64, v: u32)
        requires
            blocks.wf(old(m).words()),
            blocks.owned(b),
            k < BLOCK_WORDS,
        ensures
            blocks.wf(final(m).words()),
            bw(final(m).words(), b) == bw(old(m).words(), b).update(k as int, v),
            forall|c: u32|
                #![trigger bw(final(m).words(), c)]
                c != b && blocks.owned(c) ==> bw(final(m).words(), c) == bw(old(m).words(), c),
    {
        let ghost before = m.words();
        proof {
            lemma_base_monotone(b, blocks.high_water);
        }
        blocks.write_owned(m, b, k, v);
        proof {
            let after = m.words();
            assert(bw(after, b) =~= bw(before, b).update(k as int, v));
            assert forall|c: u32|
                #![trigger bw(after, c)]
                c != b && blocks.owned(c) implies bw(after, c) == bw(before, c) by {
                lemma_base_monotone(c, blocks.high_water);
                assert forall|i: int| 0 <= i < BLOCK_WORDS implies #[trigger] bw(after, c)[i] == bw(
                    before,
                    c,
                )[i] by {
                    lemma_distinct_base(c, b, i, k as int);
                }
                assert(bw(after, c) =~= bw(before, c));
            }
        }
    }
}


/// Splitting `x` into its low and high words and joining them gives `x` back.
pub proof fn lemma_join_split(x: u64)
    ensures
        join_u64(x as u32, (x >> 32u64) as u32) == x,
{
    let lo = x as u32;
    let hi = (x >> 32u64) as u32;
    assert((lo as u64) | ((hi as u64) << 32u64) == x) by (bit_vector)
        requires
            lo == x as u32,
            hi == (x >> 32u64) as u32,
    ;
}

/// `seq` with entry `j` removed by moving the last entry into its place.
pub open spec fn swap_remove(seq: Seq<Entry>, j: int) -> Seq<Entry> {
    if j == seq.len() - 1 {
        seq.drop_last()
    } else {
        seq.update(j, seq.last()).drop_last()
    }
}

/// Preconditions shared by every line operation on bucket `b`.
pub open spec fn io_ok(blocks: &Blocks, words: Seq<u32>, b: u32) -> bool {
    &&& blocks.wf(words)
    &&& blocks.owned(b)
    &&& lines_wf(bw(words, b))
}

/// What a line operation on line `l` of bucket `b` leaves untouched: the allocator, every other
/// owned block, the bucket header and every other line.
pub open spec fn line_op_frame(blocks: &Blocks, before: Seq<u32>, after: Seq<u32>, b: u32, l: int) -> bool {
    &&& blocks.wf(after)
    &&& lines_wf(bw(after, b))
    &&& forall|c: u32|
        #![trigger bw(after, c)]
        c != b && blocks.owned(c) ==> bw(after, c) == bw(before, c)
    &&& bw(after, b)[0] == bw(before, b)[0]
    &&& bw(after, b)[1] == bw(before, b)[1]
    &&& forall|l2: int|
        #![trigger line(bw(after, b), l2)]
        0 <= l2 < LINES && l2 != l ==> line(bw(after, b), l2) == line(bw(before, b), l2)
}

/// Reads of one bucket line's entries, proved against [`line`].
pub struct Lines;

impl Lines {
    /// Live entries in line `l` of bucket block `b`, at most [`CAP`].
    pub fn count<M: Mem>(blocks: &Blocks, m: &M, b: u32, l: u64) -> (r: u64)
        requires
            io_ok(blocks, m.words(), b),
            l < LINES,
        ensures
            r == line(bw(m.words(), b), l as int).len(),
            r <= CAP,
    {
        proof {
            lemma_line_range(l as int, 0);
        }
        u64::from(BlockIo::read(blocks, m, b, HDR_WORDS + l * LINE_WORDS))
    }

    /// Key of entry `j` in line `l` of bucket block `b`.
    pub fn key<M: Mem>(blocks: &Blocks, m: &M, b: u32, l: u64, j: u64) -> (r: Key)
        requires
            io_ok(blocks, m.words(), b),
            l < LINES,
            j < CAP,
        ensures
            r == key_at(bw(m.words(), b), l as int, j as int),
    {
        proof {
            lemma_line_range(l as int, 3 + 3 * j);
        }
        let at = HDR_WORDS + l * LINE_WORDS + 1 + 3 * j;
        let shard = BlockIo::read(blocks, m, b, at);
        let vertex = BlockIo::read(blocks, m, b, at + 1);
        let passage = BlockIo::read(blocks, m, b, at + 2);
        Key { shard, vertex, passage }
    }

    /// Value of entry `j` in line `l` of bucket block `b`.
    pub fn val<M: Mem>(blocks: &Blocks, m: &M, b: u32, l: u64, j: u64) -> (r: Val)
        requires
            io_ok(blocks, m.words(), b),
            l < LINES,
            j < CAP,
        ensures
            r == val_at(bw(m.words(), b), l as int, j as int),
    {
        proof {
            lemma_line_range(l as int, VALS_OFF + 4 * j + 3);
        }
        let at = HDR_WORDS + l * LINE_WORDS + VALS_OFF + 4 * j;
        let lo = BlockIo::read(blocks, m, b, at);
        let hi = BlockIo::read(blocks, m, b, at + 1);
        let part = BlockIo::read(blocks, m, b, at + 2);
        let slot = BlockIo::read(blocks, m, b, at + 3);
        Val { stamp: u64::from(lo) | (u64::from(hi) << 32u64), part, slot }
    }

    /// The position of `key` in line `l`, if present.
    pub fn find<M: Mem>(blocks: &Blocks, m: &M, b: u32, l: u64, key: Key) -> (r: Option<u64>)
        requires
            io_ok(blocks, m.words(), b),
            l < LINES,
        ensures
            match r {
                Some(j) => j < line(bw(m.words(), b), l as int).len() && line(
                    bw(m.words(), b),
                    l as int,
                )[j as int].key == key,
                None => forall|j: int|
                    0 <= j < line(bw(m.words(), b), l as int).len() ==> #[trigger] line(
                        bw(m.words(), b),
                        l as int,
                    )[j].key != key,
            },
    {
        let n = Self::count(blocks, m, b, l);
        let mut j: u64 = 0;
        while j < n
            invariant
                io_ok(blocks, m.words(), b),
                l < LINES,
                n == line(bw(m.words(), b), l as int).len(),
                n <= CAP,
                j <= n,
                forall|i: int| 0 <= i < j ==> #[trigger] line(bw(m.words(), b), l as int)[i].key != key,
            decreases n - j,
        {
            let k = Self::key(blocks, m, b, l, j);
            if k.shard == key.shard && k.vertex == key.vertex && k.passage == key.passage {
                return Some(j);
            }
            j += 1;
        }
        None
    }

    /// Writes entry slot `j` of line `l` (key and value words) without touching the count.
    fn write_slot<M: Mem>(blocks: &Blocks, m: &mut M, b: u32, l: u64, j: u64, e: Entry)
        requires
            blocks.wf(old(m).words()),
            blocks.owned(b),
            bw(old(m).words(), b).len() == BLOCK_WORDS,
            l < LINES,
            j < CAP,
        ensures
            blocks.wf(final(m).words()),
            forall|c: u32|
                #![trigger bw(final(m).words(), c)]
                c != b && blocks.owned(c) ==> bw(final(m).words(), c) == bw(old(m).words(), c),
            bw(final(m).words(), b).len() == BLOCK_WORDS,
            key_at(bw(final(m).words(), b), l as int, j as int) == e.key,
            val_at(bw(final(m).words(), b), l as int, j as int) == e.val,
            forall|o: int|
                0 <= o < BLOCK_WORDS && o != lb(l as int) + 1 + 3 * j && o != lb(l as int) + 2 + 3
                    * j && o != lb(l as int) + 3 + 3 * j && !(lb(l as int) + VALS_OFF + 4 * j <= o < lb(l as int) + VALS_OFF + 4 * j
                    + 4) ==> #[trigger] bw(final(m).words(), b)[o] == bw(old(m).words(), b)[o],
    {
        proof {
            lemma_line_range(l as int, VALS_OFF + 4 * j + 3);
            lemma_join_split(e.val.stamp);
        }
        let k = HDR_WORDS + l * LINE_WORDS + 1 + 3 * j;
        BlockIo::write(blocks, m, b, k, e.key.shard);
        BlockIo::write(blocks, m, b, k + 1, e.key.vertex);
        BlockIo::write(blocks, m, b, k + 2, e.key.passage);
        let v = HDR_WORDS + l * LINE_WORDS + VALS_OFF + 4 * j;
        BlockIo::write(blocks, m, b, v, e.val.stamp as u32);
        BlockIo::write(blocks, m, b, v + 1, (e.val.stamp >> 32u64) as u32);
        BlockIo::write(blocks, m, b, v + 2, e.val.part);
        BlockIo::write(blocks, m, b, v + 3, e.val.slot);
    }

    /// Appends `e` to line `l`, which must have room.
    pub fn push<M: Mem>(blocks: &Blocks, m: &mut M, b: u32, l: u64, e: Entry)
        requires
            io_ok(blocks, old(m).words(), b),
            l < LINES,
            line(bw(old(m).words(), b), l as int).len() < CAP,
        ensures
            line_op_frame(blocks, old(m).words(), final(m).words(), b, l as int),
            line(bw(final(m).words(), b), l as int) == line(bw(old(m).words(), b), l as int).push(e),
    {
        let ghost s0 = bw(m.words(), b);
        let n = Self::count(blocks, m, b, l);
        Self::write_slot(blocks, m, b, l, n, e);
        proof {
            lemma_line_range(l as int, 0);
        }
        BlockIo::write(blocks, m, b, HDR_WORDS + l * LINE_WORDS, (n + 1) as u32);
        proof {
            let s1 = bw(m.words(), b);
            let li = l as int;
            assert forall|o: int| 0 <= o < BLOCK_WORDS && !in_line(o, li) implies #[trigger] s1[o]
                == s0[o] by {}
            lemma_lines_frame(s0, s1, li);
            assert forall|j: int| 0 <= j < n implies #[trigger] line(s1, li)[j] == line(s0, li)[j] by {
                let v0 = lb(li) + VALS_OFF + 4 * j;
                assert(s1[lb(li) + 1 + 3 * j] == s0[lb(li) + 1 + 3 * j]);
                assert(s1[lb(li) + 2 + 3 * j] == s0[lb(li) + 2 + 3 * j]);
                assert(s1[lb(li) + 3 + 3 * j] == s0[lb(li) + 3 + 3 * j]);
                assert(s1[v0] == s0[v0] && s1[v0 + 1] == s0[v0 + 1]);
                assert(s1[v0 + 2] == s0[v0 + 2] && s1[v0 + 3] == s0[v0 + 3]);
            }
            assert(line(s1, li) =~= line(s0, li).push(e));
            assert forall|l2: int| #![trigger s1[lb(l2)]] 0 <= l2 < LINES implies s1[lb(l2)] <= CAP by {
                if l2 != li {
                    lemma_line_range(l2, 0);
                }
            }
        }
    }

    /// Replaces the value of entry `j` of line `l`; its key stays.
    pub fn set_val<M: Mem>(blocks: &Blocks, m: &mut M, b: u32, l: u64, j: u64, v: Val)
        requires
            io_ok(blocks, old(m).words(), b),
            l < LINES,
            j < line(bw(old(m).words(), b), l as int).len(),
        ensures
            line_op_frame(blocks, old(m).words(), final(m).words(), b, l as int),
            line(bw(final(m).words(), b), l as int) == line(bw(old(m).words(), b), l as int).update(
                j as int,
                Entry { key: line(bw(old(m).words(), b), l as int)[j as int].key, val: v },
            ),
    {
        let ghost s0 = bw(m.words(), b);
        let key = Self::key(blocks, m, b, l, j);
        Self::write_slot(blocks, m, b, l, j, Entry { key, val: v });
        proof {
            let s1 = bw(m.words(), b);
            let li = l as int;
            lemma_line_range(li, 0);
            assert forall|o: int| 0 <= o < BLOCK_WORDS && !in_line(o, li) implies #[trigger] s1[o]
                == s0[o] by {}
            lemma_lines_frame(s0, s1, li);
            let n = s0[lb(li)] as int;
            assert(s1[lb(li)] == s0[lb(li)]);
            assert forall|i: int| 0 <= i < n && i != j implies #[trigger] line(s1, li)[i] == line(s0, li)[i] by {
                let v0 = lb(li) + VALS_OFF + 4 * i;
                assert(s1[lb(li) + 1 + 3 * i] == s0[lb(li) + 1 + 3 * i]);
                assert(s1[lb(li) + 2 + 3 * i] == s0[lb(li) + 2 + 3 * i]);
                assert(s1[lb(li) + 3 + 3 * i] == s0[lb(li) + 3 + 3 * i]);
                assert(s1[v0] == s0[v0] && s1[v0 + 1] == s0[v0 + 1]);
                assert(s1[v0 + 2] == s0[v0 + 2] && s1[v0 + 3] == s0[v0 + 3]);
            }
            assert(line(s1, li) =~= line(s0, li).update(j as int, Entry { key: line(s0, li)[j as int].key, val: v }));
            assert forall|l2: int| #![trigger s1[lb(l2)]] 0 <= l2 < LINES implies s1[lb(l2)] <= CAP by {
                if l2 != li {
                    lemma_line_range(l2, 0);
                }
            }
        }
    }

    /// Removes entry `j` of line `l` by moving the last entry into its place.
    pub fn swap_remove<M: Mem>(blocks: &Blocks, m: &mut M, b: u32, l: u64, j: u64)
        requires
            io_ok(blocks, old(m).words(), b),
            l < LINES,
            j < line(bw(old(m).words(), b), l as int).len(),
        ensures
            line_op_frame(blocks, old(m).words(), final(m).words(), b, l as int),
            line(bw(final(m).words(), b), l as int) == swap_remove(
                line(bw(old(m).words(), b), l as int),
                j as int,
            ),
    {
        let ghost s0 = bw(m.words(), b);
        let n = Self::count(blocks, m, b, l);
        let last = n - 1;
        if j != last {
            let key = Self::key(blocks, m, b, l, last);
            let val = Self::val(blocks, m, b, l, last);
            Self::write_slot(blocks, m, b, l, j, Entry { key, val });
        }
        let ghost s_mid = bw(m.words(), b);
        proof {
            lemma_line_range(l as int, 0);
        }
        BlockIo::write(blocks, m, b, HDR_WORDS + l * LINE_WORDS, last as u32);
        proof {
            let s1 = bw(m.words(), b);
            let li = l as int;
            assert forall|o: int| 0 <= o < BLOCK_WORDS && !in_line(o, li) implies #[trigger] s1[o]
                == s0[o] by {}
            lemma_lines_frame(s0, s1, li);
            assert forall|i: int| 0 <= i < last && i != j implies #[trigger] line(s1, li)[i] == line(s0, li)[i] by {
                let v0 = lb(li) + VALS_OFF + 4 * i;
                assert(s1[lb(li) + 1 + 3 * i] == s0[lb(li) + 1 + 3 * i]);
                assert(s1[lb(li) + 2 + 3 * i] == s0[lb(li) + 2 + 3 * i]);
                assert(s1[lb(li) + 3 + 3 * i] == s0[lb(li) + 3 + 3 * i]);
                assert(s1[v0] == s0[v0] && s1[v0 + 1] == s0[v0 + 1]);
                assert(s1[v0 + 2] == s0[v0 + 2] && s1[v0 + 3] == s0[v0 + 3]);
            }
            if j != last {
                assert(key_at(s1, li, j as int) == key_at(s_mid, li, j as int));
                assert(val_at(s1, li, j as int) == val_at(s_mid, li, j as int));
                assert(line(s1, li)[j as int] == line(s0, li).last());
            }
            assert(line(s1, li) =~= swap_remove(line(s0, li), j as int));
            assert forall|l2: int| #![trigger s1[lb(l2)]] 0 <= l2 < LINES implies s1[lb(l2)] <= CAP by {
                if l2 != li {
                    lemma_line_range(l2, 0);
                }
            }
        }
    }
}

} // verus!
