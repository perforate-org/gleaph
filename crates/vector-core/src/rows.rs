//! A row segment: an owned block holding a fixed number of rows of one index.
//!
//! Layout for geometry `g` (rows per block `R`, payload words per row `PW`): the keys (three words per
//! row) come first, then a bitmap of dead rows (`ceil(R / 32)` words), then the payloads (`PW` words
//! per row). The payload is the row's stored vector words (and code words), opaque to the core but
//! tracked exactly, so moving a row can be proved to keep its bytes.
//!
//! [`row`] is the abstract row read from the block's words; each operation changes only the row it
//! names.

#[cfg(verus_keep_ghost)]
use crate::blocks::base;
use crate::blocks::{BLOCK_WORDS, Blocks};
#[cfg(verus_keep_ghost)]
use crate::bucket::bw;
use crate::bucket::{BlockIo, Key};
use crate::mem::Mem;
use vstd::prelude::*;

verus! {

/// Rows per segment block and payload words per row; fixed per index.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Geom {
    /// Rows per segment block, `1..=4096`.
    pub rows: u64,
    /// Payload words per row.
    pub pw: u64,
}

/// Words of the dead-row bitmap: one bit per row.
pub open spec fn bm(g: Geom) -> int {
    (g.rows as int + 31) / 32
}

/// The segment shape is valid: keys, bitmap and payloads of every row fit one block.
pub open spec fn geom_wf(g: Geom) -> bool {
    &&& 1 <= g.rows <= 4096
    &&& 1 <= g.pw <= BLOCK_WORDS
    &&& 3 * g.rows + bm(g) + g.rows * g.pw <= BLOCK_WORDS
}

/// Bitmap word holding row `i`'s dead bit.
pub open spec fn dead_word(g: Geom, i: int) -> int {
    3 * g.rows + i / 32
}

/// First payload word of row `i`.
pub open spec fn pay_off(g: Geom, i: int) -> int {
    3 * g.rows + bm(g) + i * g.pw
}

/// A row as the model sees it (ghost: never built at run time).
pub ghost struct Row {
    /// Subject the row belongs to.
    pub key: Key,
    /// Whether the row is marked dead.
    pub dead: bool,
    /// The row's stored vector words.
    pub payload: Seq<u32>,
}

/// Bit `b` of `w`, lowest first.
pub open spec fn bit(w: u32, b: int) -> bool {
    (w >> (b as u32)) & 1u32 == 1u32
}

/// Row `i` as read from segment block contents `s`.
pub open spec fn row(s: Seq<u32>, g: Geom, i: int) -> Row {
    Row {
        key: Key { shard: s[3 * i], vertex: s[3 * i + 1], passage: s[3 * i + 2] },
        dead: bit(s[dead_word(g, i)], i % 32),
        payload: s.subrange(pay_off(g, i), pay_off(g, i) + g.pw),
    }
}

/// Where row `i`'s words sit, and that different rows' words never meet.
pub proof fn lemma_row_layout(g: Geom, i: int)
    requires
        geom_wf(g),
        0 <= i < g.rows,
    ensures
        0 <= 3 * i + 2 < 3 * g.rows,
        3 * g.rows <= dead_word(g, i) < 3 * g.rows + bm(g),
        3 * g.rows + bm(g) <= pay_off(g, i),
        pay_off(g, i) + g.pw <= BLOCK_WORDS,
        forall|j: int|
            0 <= j < g.rows && j != i ==> #[trigger] pay_off(g, j) + g.pw <= pay_off(g, i) || pay_off(
                g,
                i,
            ) + g.pw <= pay_off(g, j),
{
    let r = g.rows as int;
    let p = g.pw as int;
    assert(i * p + p <= r * p) by (nonlinear_arith)
        requires
            0 <= i < r,
            0 <= p,
    ;
    assert(0 <= i * p) by (nonlinear_arith)
        requires
            0 <= i,
            0 <= p,
    ;
    assert forall|j: int| 0 <= j < r && j != i implies #[trigger] pay_off(g, j) + p <= pay_off(g, i)
        || pay_off(g, i) + p <= pay_off(g, j) by {
        if j < i {
            assert(j * p + p <= i * p) by (nonlinear_arith)
                requires
                    j < i,
                    0 <= p,
            ;
        } else {
            assert(i * p + p <= j * p) by (nonlinear_arith)
                requires
                    i < j,
                    0 <= p,
            ;
        }
    }
}

/// Setting or clearing bit `a` of a word leaves every other bit.
pub proof fn lemma_bit_update(w: u32, a: u32)
    requires
        a < 32,
    ensures
        bit(w | (1u32 << a), a as int),
        !bit(w & !(1u32 << a), a as int),
        forall|b: u32| b < 32 && b != a ==> #[trigger] bit(w | (1u32 << a), b as int) == bit(w, b as int),
        forall|b: u32| b < 32 && b != a ==> #[trigger] bit(w & !(1u32 << a), b as int) == bit(w, b as int),
{
    assert(((w | (1u32 << a)) >> a) & 1u32 == 1u32) by (bit_vector)
        requires
            a < 32,
    ;
    assert(((w & !(1u32 << a)) >> a) & 1u32 == 0u32) by (bit_vector)
        requires
            a < 32,
    ;
    assert forall|b: u32| b < 32 && b != a implies #[trigger] bit(w | (1u32 << a), b as int) == bit(
        w,
        b as int,
    ) by {
        assert(((w | (1u32 << a)) >> b) & 1u32 == (w >> b) & 1u32) by (bit_vector)
            requires
                a < 32,
                b < 32,
                a != b,
        ;
    }
    assert forall|b: u32| b < 32 && b != a implies #[trigger] bit(w & !(1u32 << a), b as int) == bit(
        w,
        b as int,
    ) by {
        assert(((w & !(1u32 << a)) >> b) & 1u32 == (w >> b) & 1u32) by (bit_vector)
            requires
                a < 32,
                b < 32,
                a != b,
        ;
    }
}

impl BlockIo {
    /// Writes `src` into block `b` from word `k`, framed against every other owned block.
    #[verifier::spinoff_prover]
    #[verifier::rlimit(40)]
    pub fn write_words<M: Mem>(blocks: &Blocks, m: &mut M, b: u32, k: u64, src: &[u32])
        requires
            blocks.wf(old(m).words()),
            blocks.owned(b),
            k + src@.len() <= BLOCK_WORDS,
        ensures
            blocks.wf(final(m).words()),
            bw(final(m).words(), b) == bw(old(m).words(), b).subrange(0, k as int) + src@ + bw(
                old(m).words(),
                b,
            ).subrange(k + src@.len(), BLOCK_WORDS as int),
            forall|c: u32|
                #![trigger bw(final(m).words(), c)]
                c != b && blocks.owned(c) ==> bw(final(m).words(), c) == bw(old(m).words(), c),
    {
        let ghost before = m.words();
        proof {
            crate::blocks::lemma_base_monotone(b, blocks.high_water);
        }
        blocks.write_words_owned(m, b, k, src);
        proof {
            let after = m.words();
            let s0 = bw(before, b);
            let n = src@.len() as int;
            assert(bw(after, b) =~= s0.subrange(0, k as int) + src@ + s0.subrange(k + n, BLOCK_WORDS as int)) by {
                assert forall|x: int| 0 <= x < BLOCK_WORDS implies #[trigger] bw(after, b)[x] == (s0.subrange(0, k as int) + src@ + s0.subrange(k + n, BLOCK_WORDS as int))[x] by {
                    assert(bw(after, b)[x] == after[base(b) + x]);
                    if x < k {
                    } else if x < k + n {
                    } else {
                    }
                }
            }
            assert forall|c: u32|
                #![trigger bw(after, c)]
                c != b && blocks.owned(c) implies bw(after, c) == bw(before, c) by {
                crate::blocks::lemma_base_monotone(c, blocks.high_water);
                assert forall|i: int| 0 <= i < BLOCK_WORDS implies #[trigger] bw(after, c)[i] == bw(before, c)[i] by {
                    crate::blocks::lemma_distinct_base(c, b, i, 0);
                    if c < b {
                        crate::blocks::lemma_base_monotone(c, b);
                    } else {
                        crate::blocks::lemma_base_monotone(b, c);
                    }
                    assert(after[base(c) + i] == before[base(c) + i]);
                }
                assert(bw(after, c) =~= bw(before, c));
            }
        }
    }

    /// Reads `dst.len()` words of block `b` from word `k` into `dst`.
    #[verifier::spinoff_prover]
    #[verifier::rlimit(40)]
    pub fn read_words<M: Mem>(blocks: &Blocks, m: &M, b: u32, k: u64, dst: &mut [u32])
        requires
            blocks.wf(m.words()),
            blocks.owned(b),
            k + old(dst)@.len() <= BLOCK_WORDS,
        ensures
            final(dst)@ == bw(m.words(), b).subrange(k as int, k + old(dst)@.len()),
            final(dst)@.len() == old(dst)@.len(),
    {
        proof {
            crate::blocks::lemma_base_monotone(b, blocks.high_water);
        }
        let ghost n = dst@.len();
        blocks.read_words_block(m, b, k, dst);
        proof {
            assert forall|x: int| 0 <= x < n implies #[trigger] dst@[x] == bw(m.words(), b).subrange(k as int, k + n)[x] by {
                assert(dst@[x] == m.words()[base(b) + k + x]);
            }
            assert(dst@ =~= bw(m.words(), b).subrange(k as int, k + n));
        }
    }
}


/// What a row operation on row `i` of segment `b` leaves alone: the allocator, every other owned
/// block, and every other row.
pub open spec fn row_frame(blocks: &Blocks, before: Seq<u32>, after: Seq<u32>, b: u32, g: Geom, i: int) -> bool {
    &&& blocks.wf(after)
    &&& forall|c: u32|
        #![trigger bw(after, c)]
        c != b && blocks.owned(c) ==> bw(after, c) == bw(before, c)
    &&& forall|j: int|
        #![trigger row(bw(after, b), g, j)]
        0 <= j < g.rows && j != i ==> row(bw(after, b), g, j) == row(bw(before, b), g, j)
}

/// Reads and writes of the rows in one segment block, proved against [`row`].
pub struct Segment;

#[expect(clippy::manual_div_ceil, reason = "`div_ceil` has no specification in the pinned Verus release, so offsets open-code it.")]
impl Segment {
    /// Key of row `i` in segment block `b`.
    #[expect(unused_variables, reason = "`g` bounds `i` in the contract only.")]
    pub fn key<M: Mem>(blocks: &Blocks, m: &M, b: u32, g: Geom, i: u64) -> (r: Key)
        requires
            blocks.wf(m.words()),
            blocks.owned(b),
            geom_wf(g),
            i < g.rows,
        ensures
            r == row(bw(m.words(), b), g, i as int).key,
    {
        proof {
            lemma_row_layout(g, i as int);
        }
        let shard = BlockIo::read(blocks, m, b, 3 * i);
        let vertex = BlockIo::read(blocks, m, b, 3 * i + 1);
        let passage = BlockIo::read(blocks, m, b, 3 * i + 2);
        Key { shard, vertex, passage }
    }

    /// Whether row `i` in segment block `b` is marked dead.
    pub fn is_dead<M: Mem>(blocks: &Blocks, m: &M, b: u32, g: Geom, i: u64) -> (r: bool)
        requires
            blocks.wf(m.words()),
            blocks.owned(b),
            geom_wf(g),
            i < g.rows,
        ensures
            r == row(bw(m.words(), b), g, i as int).dead,
    {
        proof {
            lemma_row_layout(g, i as int);
        }
        let w = BlockIo::read(blocks, m, b, 3 * g.rows + i / 32);
        (w >> ((i % 32) as u32)) & 1u32 == 1u32
    }

    /// Reads row `i`'s payload into `dst`, which holds exactly one payload.
    pub fn payload_into<M: Mem>(blocks: &Blocks, m: &M, b: u32, g: Geom, i: u64, dst: &mut [u32])
        requires
            blocks.wf(m.words()),
            blocks.owned(b),
            geom_wf(g),
            i < g.rows,
            old(dst)@.len() == g.pw,
        ensures
            final(dst)@ == row(bw(m.words(), b), g, i as int).payload,
            final(dst)@.len() == old(dst)@.len(),
    {
        proof {
            lemma_row_layout(g, i as int);
        }
        BlockIo::read_words(blocks, m, b, 3 * g.rows + (g.rows + 31) / 32 + i * g.pw, dst);
    }

    /// Reads `dst.len()` words of row `i`'s payload, from word `off` of it, into `dst`.
    pub fn payload_part_into<M: Mem>(
        blocks: &Blocks,
        m: &M,
        b: u32,
        g: Geom,
        i: u64,
        off: u64,
        dst: &mut [u32],
    )
        requires
            blocks.wf(m.words()),
            blocks.owned(b),
            geom_wf(g),
            i < g.rows,
            off + old(dst)@.len() <= g.pw,
        ensures
            final(dst)@ == row(bw(m.words(), b), g, i as int).payload.subrange(
                off as int,
                off + old(dst)@.len(),
            ),
            final(dst)@.len() == old(dst)@.len(),
    {
        proof {
            lemma_row_layout(g, i as int);
        }
        let ghost n = dst@.len();
        let ghost s = bw(m.words(), b);
        BlockIo::read_words(blocks, m, b, 3 * g.rows + (g.rows + 31) / 32 + i * g.pw + off, dst);
        proof {
            assert(dst@ =~= row(s, g, i as int).payload.subrange(off as int, off + n));
        }
    }

    /// Sets the dead bit of row `i` to `dead`; its key and payload stay.
    fn set_dead<M: Mem>(blocks: &Blocks, m: &mut M, b: u32, g: Geom, i: u64, dead: bool)
        requires
            blocks.wf(old(m).words()),
            blocks.owned(b),
            geom_wf(g),
            i < g.rows,
        ensures
            row_frame(blocks, old(m).words(), final(m).words(), b, g, i as int),
            row(bw(final(m).words(), b), g, i as int) == (Row { dead, ..row(bw(old(m).words(), b), g, i as int) }),
    {
        let ghost s0 = bw(m.words(), b);
        proof {
            lemma_row_layout(g, i as int);
        }
        let at = 3 * g.rows + i / 32;
        let w = BlockIo::read(blocks, m, b, at);
        let a = (i % 32) as u32;
        let nw = if dead { w | (1u32 << a) } else { w & !(1u32 << a) };
        BlockIo::write(blocks, m, b, at, nw);
        proof {
            let s1 = bw(m.words(), b);
            let ii = i as int;
            lemma_bit_update(w, a);
            assert(row(s1, g, ii).payload =~= row(s0, g, ii).payload) by {
                assert forall|x: int| 0 <= x < g.pw implies #[trigger] s1[pay_off(g, ii) + x] == s0[pay_off(g, ii) + x] by {}
            }
            assert forall|j: int|
                #![trigger row(s1, g, j)]
                0 <= j < g.rows && j != ii implies row(s1, g, j) == row(s0, g, j) by {
                lemma_row_layout(g, j);
                assert(row(s1, g, j).payload =~= row(s0, g, j).payload) by {
                    assert forall|x: int| 0 <= x < g.pw implies #[trigger] s1[pay_off(g, j) + x] == s0[pay_off(g, j) + x] by {}
                }
                if dead_word(g, j) == at {
                    assert((j % 32) as u32 != a);
                    assert(bit(s1[dead_word(g, j)], j % 32) == bit(w, ((j % 32) as u32) as int));
                }
            }
        }
    }

    /// Marks row `i` dead.
    pub fn kill<M: Mem>(blocks: &Blocks, m: &mut M, b: u32, g: Geom, i: u64)
        requires
            blocks.wf(old(m).words()),
            blocks.owned(b),
            geom_wf(g),
            i < g.rows,
        ensures
            row_frame(blocks, old(m).words(), final(m).words(), b, g, i as int),
            row(bw(final(m).words(), b), g, i as int) == (Row { dead: true, ..row(bw(old(m).words(), b), g, i as int) }),
    {
        Self::set_dead(blocks, m, b, g, i, true);
    }

    /// Writes a live row `i` holding `key` and `payload`.
    #[verifier::spinoff_prover]
    #[verifier::rlimit(60)]
    pub fn put<M: Mem>(blocks: &Blocks, m: &mut M, b: u32, g: Geom, i: u64, key: Key, payload: &[u32])
        requires
            blocks.wf(old(m).words()),
            blocks.owned(b),
            geom_wf(g),
            i < g.rows,
            payload@.len() == g.pw,
        ensures
            row_frame(blocks, old(m).words(), final(m).words(), b, g, i as int),
            row(bw(final(m).words(), b), g, i as int) == (Row { key, dead: false, payload: payload@ }),
    {
        let ghost s0 = bw(m.words(), b);
        proof {
            lemma_row_layout(g, i as int);
        }
        BlockIo::write(blocks, m, b, 3 * i, key.shard);
        BlockIo::write(blocks, m, b, 3 * i + 1, key.vertex);
        BlockIo::write(blocks, m, b, 3 * i + 2, key.passage);
        let p = 3 * g.rows + (g.rows + 31) / 32 + i * g.pw;
        BlockIo::write_words(blocks, m, b, p, payload);
        let ghost s2 = bw(m.words(), b);
        proof {
            let ii = i as int;
            assert forall|j: int|
                #![trigger row(s2, g, j)]
                0 <= j < g.rows && j != ii implies row(s2, g, j) == row(s0, g, j) by {
                lemma_row_layout(g, j);
                assert(row(s2, g, j).payload =~= row(s0, g, j).payload) by {
                    assert forall|x: int| 0 <= x < g.pw implies #[trigger] s2[pay_off(g, j) + x] == s0[pay_off(g, j) + x] by {}
                }
            }
            assert(row(s2, g, ii).payload =~= payload@);
            assert(row(s2, g, ii).key == key);
        }
        Self::set_dead(blocks, m, b, g, i, false);
    }
}

} // verus!

#[cfg(test)]
mod tests {
    use super::{Geom, Segment};
    use crate::blocks::Blocks;
    use crate::bucket::Key;
    use crate::mem::VecMem;

    #[test]
    fn rows_round_trip_without_touching_neighbours() {
        let mut m = VecMem::new();
        let mut blocks = Blocks::format(&mut m).expect("format");
        let b = blocks.alloc(&mut m).expect("segment");
        // 1536-dim f32 rows plus a 65-word code: ten rows per block.
        let g = Geom { rows: 10, pw: 1601 };
        let payload = |i: u32| (0..1601).map(|x| x ^ (i << 20)).collect::<Vec<u32>>();
        for i in 0..10u64 {
            let key = Key {
                shard: 1,
                vertex: 100 + i as u32,
                passage: 0,
            };
            Segment::put(&blocks, &mut m, b, g, i, key, &payload(i as u32));
        }
        Segment::kill(&blocks, &mut m, b, g, 3);
        Segment::kill(&blocks, &mut m, b, g, 9);
        for i in 0..10u64 {
            assert_eq!(Segment::key(&blocks, &m, b, g, i).vertex, 100 + i as u32);
            assert_eq!(Segment::is_dead(&blocks, &m, b, g, i), i == 3 || i == 9);
            let mut got = vec![0u32; 1601];
            Segment::payload_into(&blocks, &m, b, g, i, &mut got);
            assert_eq!(got, payload(i as u32));
        }
        // Reviving a row clears only its own dead bit.
        Segment::put(
            &blocks,
            &mut m,
            b,
            g,
            3,
            Key {
                shard: 2,
                vertex: 7,
                passage: 0,
            },
            &payload(77),
        );
        assert!(!Segment::is_dead(&blocks, &m, b, g, 3));
        assert!(Segment::is_dead(&blocks, &m, b, g, 9));
        let mut got = vec![0u32; 1601];
        Segment::payload_into(&blocks, &m, b, g, 3, &mut got);
        assert_eq!(got, payload(77));
    }
}
