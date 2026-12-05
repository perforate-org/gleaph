//! Map operations on one bucket, proved against its abstract map [`bget`].
//!
//! A key goes into the emptier of its two lines; a bucket reports itself full only when both are.
//! Every operation keeps [`bucket_wf`], changes `bget` at its own key only, and leaves the header and
//! every other block alone.

#[cfg(verus_keep_ghost)]
use crate::blocks::BLOCK_WORDS;
use crate::blocks::Blocks;
use crate::bucket::{BlockIo, CAP, Entry, HDR_WORDS, Key, LINE_WORDS, LINES, Lines, Val};
#[cfg(verus_keep_ghost)]
use crate::bucket::{bw, io_ok, lb, lemma_line_range, line, swap_remove};
use crate::mem::Mem;
use crate::table_spec::hash;
#[cfg(verus_keep_ghost)]
use crate::table_spec::{
    bget, bucket_wf, has, lemma_bget_absent, lemma_bget_none_absent, lemma_bget_present,
    lemma_bget_some_position, lemma_bget_transfer, line1, line2, spec_hash,
};
use vstd::prelude::*;

verus! {

/// What a bucket operation leaves alone, and that the bucket stays well formed.
pub open spec fn bucket_frame(blocks: &Blocks, before: Seq<u32>, after: Seq<u32>, b: u32) -> bool {
    &&& blocks.wf(after)
    &&& forall|c: u32|
        #![trigger bw(after, c)]
        c != b && blocks.owned(c) ==> bw(after, c) == bw(before, c)
    &&& bw(after, b)[0] == bw(before, b)[0]
    &&& bw(after, b)[1] == bw(before, b)[1]
    &&& bucket_wf(bw(after, b))
}

/// The two lines of a bucket that may hold `k` ([`line1`], [`line2`]).
#[must_use]
pub fn lines_of(k: Key) -> (r: (u64, u64))
    ensures
        r.0 == line1(k),
        r.1 == line2(k),
        r.0 < LINES,
        r.1 < LINES,
{
    let h = hash(k);
    ((h >> 32u64) % LINES, ((h >> 13u64) & 0x7FFFFu64) % LINES)
}

/// Map operations on one subject-table bucket block, proved against [`bget`].
pub struct Bucket;

impl Bucket {
    /// Makes owned block `b` an empty bucket with header `(depth, pattern)`.
    pub fn format<M: Mem>(blocks: &Blocks, m: &mut M, b: u32, depth: u32, pattern: u32)
        requires
            blocks.wf(old(m).words()),
            blocks.owned(b),
        ensures
            blocks.wf(final(m).words()),
            forall|c: u32|
                #![trigger bw(final(m).words(), c)]
                c != b && blocks.owned(c) ==> bw(final(m).words(), c) == bw(old(m).words(), c),
            bw(final(m).words(), b)[0] == depth,
            bw(final(m).words(), b)[1] == pattern,
            io_ok(blocks, final(m).words(), b),
            bucket_wf(bw(final(m).words(), b)),
            forall|k: Key| #[trigger] bget(bw(final(m).words(), b), k) is None,
            forall|l: int| 0 <= l < LINES ==> #[trigger] line(bw(final(m).words(), b), l).len() == 0,
    {
        BlockIo::write(blocks, m, b, 0, depth);
        BlockIo::write(blocks, m, b, 1, pattern);
        let mut l: u64 = 0;
        while l < LINES
            invariant
                blocks.wf(m.words()),
                blocks.owned(b),
                forall|c: u32|
                    #![trigger bw(m.words(), c)]
                    c != b && blocks.owned(c) ==> bw(m.words(), c) == bw(old(m).words(), c),
                bw(m.words(), b).len() == BLOCK_WORDS,
                bw(m.words(), b)[0] == depth,
                bw(m.words(), b)[1] == pattern,
                l <= LINES,
                forall|l2: int| #![trigger bw(m.words(), b)[lb(l2)]] 0 <= l2 < l ==> bw(m.words(), b)[lb(l2)] == 0,
            decreases LINES - l,
        {
            proof {
                lemma_line_range(l as int, 0);
            }
            let ghost before = bw(m.words(), b);
            BlockIo::write(blocks, m, b, HDR_WORDS + l * LINE_WORDS, 0);
            proof {
                assert forall|l2: int| #![trigger bw(m.words(), b)[lb(l2)]] 0 <= l2 < l + 1 implies bw(m.words(), b)[lb(l2)] == 0 by {
                    if l2 < l {
                        lemma_line_range(l2, 0);
                        assert(lb(l2) != lb(l as int));
                    }
                }
            }
            l += 1;
        }
        proof {
            let s = bw(m.words(), b);
            assert forall|l2: int| #![trigger s[lb(l2)]] 0 <= l2 < LINES implies s[lb(l2)] <= CAP by {}
            assert forall|l2: int| 0 <= l2 < LINES implies #[trigger] line(s, l2).len() == 0 by {}
            assert forall|k: Key| #[trigger] bget(s, k) is None by {
                assert(0 <= line1(k) < LINES) by {
                    assert((spec_hash(k) >> 32u64) % LINES < LINES);
                }
                assert(0 <= line2(k) < LINES) by {
                    assert(((spec_hash(k) >> 13u64) & 0x7FFFFu64) % LINES < LINES);
                }
                assert(line(s, line1(k)).len() == 0);
                assert(line(s, line2(k)).len() == 0);
            }
        }
    }

    /// The position and value of `k`, if present.
    pub fn get<M: Mem>(blocks: &Blocks, m: &M, b: u32, k: Key) -> (r: Option<(u64, u64, Val)>)
        requires
            io_ok(blocks, m.words(), b),
            bucket_wf(bw(m.words(), b)),
        ensures
            match r {
                Some((l, j, v)) => has(bw(m.words(), b), l as int, j as int) && line(
                    bw(m.words(), b),
                    l as int,
                )[j as int].key == k && bget(bw(m.words(), b), k) == Some(v),
                None => bget(bw(m.words(), b), k) is None,
            },
    {
        let ghost s = bw(m.words(), b);
        let (l1, l2) = lines_of(k);
        match Lines::find(blocks, m, b, l1, k) {
            Some(j) => {
                let v = Lines::val(blocks, m, b, l1, j);
                proof {
                    lemma_bget_present(s, l1 as int, j as int);
                }
                Some((l1, j, v))
            },
            None => if let Some(j) = Lines::find(blocks, m, b, l2, k) {
                let v = Lines::val(blocks, m, b, l2, j);
                proof {
                    lemma_bget_present(s, l2 as int, j as int);
                }
                Some((l2, j, v))
            } else {
                proof {
                    lemma_bget_absent(s, k);
                }
                None
            },
        }
    }

    /// Inserts an absent key into line `l`, one of its two lines, which must have room.
    pub fn insert_at<M: Mem>(blocks: &Blocks, m: &mut M, b: u32, l: u64, k: Key, v: Val)
        requires
            io_ok(blocks, old(m).words(), b),
            bucket_wf(bw(old(m).words(), b)),
            bget(bw(old(m).words(), b), k) is None,
            l == line1(k) || l == line2(k),
            line(bw(old(m).words(), b), l as int).len() < CAP,
        ensures
            bucket_frame(blocks, old(m).words(), final(m).words(), b),
            bget(bw(final(m).words(), b), k) == Some(v),
            forall|k2: Key|
                k2 != k ==> #[trigger] bget(bw(final(m).words(), b), k2) == bget(
                    bw(old(m).words(), b),
                    k2,
                ),
            forall|l2: int|
                #![trigger line(bw(final(m).words(), b), l2)]
                0 <= l2 < LINES ==> line(bw(final(m).words(), b), l2).len() == line(
                    bw(old(m).words(), b),
                    l2,
                ).len() + if l2 == l { 1int } else { 0int },
    {
        let ghost s0 = bw(m.words(), b);
        let e = Entry { key: k, val: v };
        Lines::push(blocks, m, b, l, e);
        proof {
            let s1 = bw(m.words(), b);
            let li = l as int;
            let n = s0[lb(li)];
            lemma_bget_none_absent(s0, k);
            // Positions of s1: line li gained index n holding e; everything else is as in s0.
            assert forall|l3: int, j3: int|
                #![trigger line(s1, l3)[j3]]
                has(s1, l3, j3) implies (if l3 == li && j3 == n { line(s1, l3)[j3] == e } else {
                    has(s0, l3, j3) && line(s1, l3)[j3] == line(s0, l3)[j3]
                }) by {
                if l3 != li {
                    assert(line(s1, l3) == line(s0, l3));
                }
            }
            assert(bucket_wf(s1)) by {
                assert forall|l3: int, j3: int|
                    #![trigger line(s1, l3)[j3]]
                    has(s1, l3, j3) implies (l3 == line1(line(s1, l3)[j3].key) || l3 == line2(
                        line(s1, l3)[j3].key,
                    )) by {
                    if !(l3 == li && j3 == n) {
                        assert(has(s0, l3, j3));
                    }
                }
                assert forall|a1: int, b1: int, a2: int, b2: int|
                    #![trigger line(s1, a1)[b1], line(s1, a2)[b2]]
                    has(s1, a1, b1) && has(s1, a2, b2) && line(s1, a1)[b1].key == line(
                        s1,
                        a2,
                    )[b2].key implies a1 == a2 && b1 == b2 by {
                    let first = a1 == li && b1 == n;
                    let second = a2 == li && b2 == n;
                    if !first && !second {
                        assert(line(s0, a1)[b1] == line(s1, a1)[b1]);
                        assert(line(s0, a2)[b2] == line(s1, a2)[b2]);
                    } else if first && !second {
                        assert(line(s0, a2)[b2].key != k);
                    } else if !first && second {
                        assert(line(s0, a1)[b1].key != k);
                    }
                }
            }
            lemma_bget_present(s1, li, n as int);
            assert forall|l2: int|
                #![trigger line(s1, l2)]
                0 <= l2 < LINES implies line(s1, l2).len() == line(s0, l2).len() + if l2 == li {
                    1int
                } else {
                    0int
                } by {
                if l2 != li {
                    assert(line(s1, l2) == line(s0, l2));
                }
            }
            assert forall|k2: Key| k2 != k implies #[trigger] bget(s1, k2) == bget(s0, k2) by {
                assert forall|l3: int, j3: int|
                    #![trigger line(s0, l3)[j3]]
                    has(s0, l3, j3) && line(s0, l3)[j3].key == k2 implies exists|l4: int, j4: int|
                        #![trigger line(s1, l4)[j4]]
                        has(s1, l4, j4) && line(s1, l4)[j4] == line(s0, l3)[j3] by {
                    if l3 == li {
                        assert(line(s1, l3)[j3] == line(s0, l3)[j3]);
                    } else {
                        assert(line(s1, l3) == line(s0, l3));
                    }
                    assert(has(s1, l3, j3));
                }
                assert forall|l3: int, j3: int|
                    #![trigger line(s1, l3)[j3]]
                    has(s1, l3, j3) && line(s1, l3)[j3].key == k2 implies exists|l4: int, j4: int|
                        #![trigger line(s0, l4)[j4]]
                        has(s0, l4, j4) && line(s0, l4)[j4] == line(s1, l3)[j3] by {
                    assert(has(s0, l3, j3));
                }
                lemma_bget_transfer(s0, s1, k2);
            }
        }
    }

    /// Inserts an absent key into the emptier of its lines. `false` (and no change) when both are
    /// full.
    pub fn insert<M: Mem>(blocks: &Blocks, m: &mut M, b: u32, k: Key, v: Val) -> (ok: bool)
        requires
            io_ok(blocks, old(m).words(), b),
            bucket_wf(bw(old(m).words(), b)),
            bget(bw(old(m).words(), b), k) is None,
        ensures
            ok ==> bucket_frame(blocks, old(m).words(), final(m).words(), b),
            ok ==> bget(bw(final(m).words(), b), k) == Some(v),
            ok ==> forall|k2: Key|
                k2 != k ==> #[trigger] bget(bw(final(m).words(), b), k2) == bget(
                    bw(old(m).words(), b),
                    k2,
                ),
            !ok ==> final(m).words() == old(m).words(),
    {
        let ghost s0 = bw(m.words(), b);
        let (l1, l2) = lines_of(k);
        let n1 = Lines::count(blocks, m, b, l1);
        let n2 = Lines::count(blocks, m, b, l2);
        let (l, n) = if n1 <= n2 { (l1, n1) } else { (l2, n2) };
        if n >= CAP {
            return false;
        }
        Self::insert_at(blocks, m, b, l, k, v);
        true
    }

    /// Replaces the value at a position returned by [`Bucket::get`].
    pub fn set<M: Mem>(blocks: &Blocks, m: &mut M, b: u32, l: u64, j: u64, v: Val)
        requires
            io_ok(blocks, old(m).words(), b),
            bucket_wf(bw(old(m).words(), b)),
            has(bw(old(m).words(), b), l as int, j as int),
        ensures
            bucket_frame(blocks, old(m).words(), final(m).words(), b),
            bget(bw(final(m).words(), b), line(bw(old(m).words(), b), l as int)[j as int].key)
                == Some(v),
            forall|k2: Key|
                k2 != line(bw(old(m).words(), b), l as int)[j as int].key ==> #[trigger] bget(
                    bw(final(m).words(), b),
                    k2,
                ) == bget(bw(old(m).words(), b), k2),
    {
        let ghost s0 = bw(m.words(), b);
        let ghost k = line(s0, l as int)[j as int].key;
        Lines::set_val(blocks, m, b, l, j, v);
        proof {
            let s1 = bw(m.words(), b);
            let li = l as int;
            let ji = j as int;
            // Every position keeps its key; only (li, ji) changes value.
            assert forall|l3: int, j3: int|
                #![trigger line(s1, l3)[j3]]
                has(s1, l3, j3) implies has(s0, l3, j3) && line(s1, l3)[j3].key == line(
                    s0,
                    l3,
                )[j3].key && (!(l3 == li && j3 == ji) ==> line(s1, l3)[j3] == line(s0, l3)[j3]) by {
                if l3 != li {
                    assert(line(s1, l3) == line(s0, l3));
                }
            }
            assert forall|l3: int, j3: int| #![trigger line(s0, l3)[j3]] has(s0, l3, j3) implies has(
                s1,
                l3,
                j3,
            ) by {
                if l3 != li {
                    assert(line(s1, l3) == line(s0, l3));
                }
            }
            assert(bucket_wf(s1)) by {
                assert forall|l3: int, j3: int|
                    #![trigger line(s1, l3)[j3]]
                    has(s1, l3, j3) implies (l3 == line1(line(s1, l3)[j3].key) || l3 == line2(
                        line(s1, l3)[j3].key,
                    )) by {
                    assert(has(s0, l3, j3));
                }
                assert forall|a1: int, b1: int, a2: int, b2: int|
                    #![trigger line(s1, a1)[b1], line(s1, a2)[b2]]
                    has(s1, a1, b1) && has(s1, a2, b2) && line(s1, a1)[b1].key == line(
                        s1,
                        a2,
                    )[b2].key implies a1 == a2 && b1 == b2 by {
                    assert(line(s0, a1)[b1].key == line(s0, a2)[b2].key);
                }
            }
            lemma_bget_present(s1, li, ji);
            assert forall|k2: Key| k2 != k implies #[trigger] bget(s1, k2) == bget(s0, k2) by {
                assert forall|l3: int, j3: int|
                    #![trigger line(s0, l3)[j3]]
                    has(s0, l3, j3) && line(s0, l3)[j3].key == k2 implies exists|l4: int, j4: int|
                        #![trigger line(s1, l4)[j4]]
                        has(s1, l4, j4) && line(s1, l4)[j4] == line(s0, l3)[j3] by {
                    assert(has(s1, l3, j3));
                    assert(!(l3 == li && j3 == ji));
                    assert(line(s1, l3)[j3] == line(s0, l3)[j3]);
                }
                assert forall|l3: int, j3: int|
                    #![trigger line(s1, l3)[j3]]
                    has(s1, l3, j3) && line(s1, l3)[j3].key == k2 implies exists|l4: int, j4: int|
                        #![trigger line(s0, l4)[j4]]
                        has(s0, l4, j4) && line(s0, l4)[j4] == line(s1, l3)[j3] by {
                    assert(has(s0, l3, j3));
                }
                lemma_bget_transfer(s0, s1, k2);
            }
        }
    }

    /// Removes the entry at a position returned by [`Bucket::get`].
    pub fn remove<M: Mem>(blocks: &Blocks, m: &mut M, b: u32, l: u64, j: u64)
        requires
            io_ok(blocks, old(m).words(), b),
            bucket_wf(bw(old(m).words(), b)),
            has(bw(old(m).words(), b), l as int, j as int),
        ensures
            bucket_frame(blocks, old(m).words(), final(m).words(), b),
            bget(bw(final(m).words(), b), line(bw(old(m).words(), b), l as int)[j as int].key)
                is None,
            forall|k2: Key|
                k2 != line(bw(old(m).words(), b), l as int)[j as int].key ==> #[trigger] bget(
                    bw(final(m).words(), b),
                    k2,
                ) == bget(bw(old(m).words(), b), k2),
            line(bw(final(m).words(), b), l as int) == swap_remove(
                line(bw(old(m).words(), b), l as int),
                j as int,
            ),
            forall|l2: int|
                #![trigger line(bw(final(m).words(), b), l2)]
                0 <= l2 < LINES && l2 != l ==> line(bw(final(m).words(), b), l2) == line(
                    bw(old(m).words(), b),
                    l2,
                ),
    {
        let ghost s0 = bw(m.words(), b);
        let ghost k = line(s0, l as int)[j as int].key;
        let ghost last = line(s0, l as int).len() - 1;
        Lines::swap_remove(blocks, m, b, l, j);
        proof {
            let s1 = bw(m.words(), b);
            let li = l as int;
            let ji = j as int;
            // Each position of s1 holds an entry of s0 other than the removed one.
            assert forall|l3: int, j3: int|
                #![trigger line(s1, l3)[j3]]
                has(s1, l3, j3) implies (if l3 == li && j3 == ji { has(s0, li, last)
                    && line(s1, l3)[j3] == line(s0, li)[last] } else { has(s0, l3, j3) && line(
                    s1,
                    l3,
                )[j3] == line(s0, l3)[j3] }) by {
                if l3 != li {
                    assert(line(s1, l3) == line(s0, l3));
                }
            }
            // Each entry of s0 other than the removed one is somewhere in s1.
            assert forall|l3: int, j3: int|
                #![trigger line(s0, l3)[j3]]
                has(s0, l3, j3) && !(l3 == li && j3 == ji) implies (if l3 == li && j3 == last {
                    has(s1, li, ji) && line(s1, li)[ji] == line(s0, l3)[j3] } else { has(s1, l3, j3)
                    && line(s1, l3)[j3] == line(s0, l3)[j3] }) by {
                if l3 != li {
                    assert(line(s1, l3) == line(s0, l3));
                }
            }
            assert(bucket_wf(s1)) by {
                assert forall|l3: int, j3: int|
                    #![trigger line(s1, l3)[j3]]
                    has(s1, l3, j3) implies (l3 == line1(line(s1, l3)[j3].key) || l3 == line2(
                        line(s1, l3)[j3].key,
                    )) by {
                    if l3 == li && j3 == ji {
                        assert(line(s1, l3)[j3] == line(s0, li)[last]);
                    } else {
                        assert(line(s1, l3)[j3] == line(s0, l3)[j3]);
                    }
                }
                assert forall|a1: int, b1: int, a2: int, b2: int|
                    #![trigger line(s1, a1)[b1], line(s1, a2)[b2]]
                    has(s1, a1, b1) && has(s1, a2, b2) && line(s1, a1)[b1].key == line(
                        s1,
                        a2,
                    )[b2].key implies a1 == a2 && b1 == b2 by {
                    let p1 = if a1 == li && b1 == ji { last } else { b1 };
                    let p2 = if a2 == li && b2 == ji { last } else { b2 };
                    assert(line(s1, a1)[b1] == line(s0, a1)[p1]);
                    assert(line(s1, a2)[b2] == line(s0, a2)[p2]);
                }
            }
            assert forall|l3: int, j3: int| #![trigger line(s1, l3)[j3]] has(s1, l3, j3) implies line(
                s1,
                l3,
            )[j3].key != k by {
                if l3 == li && j3 == ji {
                    assert(line(s1, l3)[j3] == line(s0, li)[last]);
                    assert(last != ji);
                } else {
                    assert(line(s1, l3)[j3] == line(s0, l3)[j3]);
                }
            }
            lemma_bget_absent(s1, k);
            assert forall|k2: Key| k2 != k implies #[trigger] bget(s1, k2) == bget(s0, k2) by {
                assert forall|l3: int, j3: int|
                    #![trigger line(s0, l3)[j3]]
                    has(s0, l3, j3) && line(s0, l3)[j3].key == k2 implies exists|l4: int, j4: int|
                        #![trigger line(s1, l4)[j4]]
                        has(s1, l4, j4) && line(s1, l4)[j4] == line(s0, l3)[j3] by {
                    assert(!(l3 == li && j3 == ji));
                    if l3 == li && j3 == last {
                        assert(has(s1, li, ji));
                    } else {
                        assert(has(s1, l3, j3));
                    }
                }
                assert forall|l3: int, j3: int|
                    #![trigger line(s1, l3)[j3]]
                    has(s1, l3, j3) && line(s1, l3)[j3].key == k2 implies exists|l4: int, j4: int|
                        #![trigger line(s0, l4)[j4]]
                        has(s0, l4, j4) && line(s0, l4)[j4] == line(s1, l3)[j3] by {
                    if l3 == li && j3 == ji {
                        assert(has(s0, li, last));
                    } else {
                        assert(has(s0, l3, j3));
                    }
                }
                lemma_bget_transfer(s0, s1, k2);
            }
        }
    }
}


/// Bit `ld` of the key's hash: which half of a splitting bucket the key belongs to.
pub open spec fn hbit(k: Key, ld: u64) -> u64 {
    (spec_hash(k) >> ld) & 1u64
}

/// Two distinct well-formed buckets, both owned, with the allocator intact.
pub open spec fn pair_ok(blocks: &Blocks, w: Seq<u32>, b: u32, nb: u32) -> bool {
    &&& io_ok(blocks, w, b)
    &&& io_ok(blocks, w, nb)
    &&& b != nb
    &&& bucket_wf(bw(w, b))
    &&& bucket_wf(bw(w, nb))
}

impl Bucket {
    /// Moves every entry of `b` whose hash bit `ld` is set into the empty bucket `nb`, line for line.
    pub fn move_half<M: Mem>(blocks: &Blocks, m: &mut M, b: u32, nb: u32, ld: u64)
        requires
            pair_ok(blocks, old(m).words(), b, nb),
            ld < 64,
            forall|k: Key| #[trigger] bget(bw(old(m).words(), nb), k) is None,
            forall|l: int| 0 <= l < LINES ==> #[trigger] line(bw(old(m).words(), nb), l).len() == 0,
        ensures
            pair_ok(blocks, final(m).words(), b, nb),
            forall|c: u32|
                #![trigger bw(final(m).words(), c)]
                c != b && c != nb && blocks.owned(c) ==> bw(final(m).words(), c) == bw(old(m).words(), c),
            bw(final(m).words(), b)[0] == bw(old(m).words(), b)[0],
            bw(final(m).words(), b)[1] == bw(old(m).words(), b)[1],
            bw(final(m).words(), nb)[0] == bw(old(m).words(), nb)[0],
            bw(final(m).words(), nb)[1] == bw(old(m).words(), nb)[1],
            forall|k: Key|
                #![trigger bget(bw(final(m).words(), nb), k)]
                hbit(k, ld) == 1 ==> bget(bw(final(m).words(), nb), k) == bget(bw(old(m).words(), b), k)
                    && bget(bw(final(m).words(), b), k) is None,
            forall|k: Key|
                #![trigger bget(bw(final(m).words(), b), k)]
                hbit(k, ld) != 1 ==> bget(bw(final(m).words(), b), k) == bget(bw(old(m).words(), b), k)
                    && bget(bw(final(m).words(), nb), k) is None,
    {
        let ghost w0 = m.words();
        let ghost s0 = bw(w0, b);
        let mut l: u64 = 0;
        while l < LINES
            invariant
                pair_ok(blocks, m.words(), b, nb),
                l <= LINES,
                ld < 64,
                forall|c: u32|
                    #![trigger bw(m.words(), c)]
                    c != b && c != nb && blocks.owned(c) ==> bw(m.words(), c) == bw(w0, c),
                bw(m.words(), b)[0] == bw(w0, b)[0],
                bw(m.words(), b)[1] == bw(w0, b)[1],
                bw(m.words(), nb)[0] == bw(w0, nb)[0],
                bw(m.words(), nb)[1] == bw(w0, nb)[1],
                forall|k: Key|
                    #![trigger bget(bw(m.words(), nb), k)]
                    bget(bw(m.words(), nb), k) is Some ==> bget(bw(m.words(), b), k) is None && hbit(k, ld) == 1,
                forall|k: Key|
                    #![trigger bget(s0, k)]
                    bget(s0, k) == if bget(bw(m.words(), b), k) is Some { bget(bw(m.words(), b), k) } else {
                        bget(bw(m.words(), nb), k) },
                forall|l2: int, j2: int|
                    #![trigger line(bw(m.words(), b), l2)[j2]]
                    0 <= l2 < l && has(bw(m.words(), b), l2, j2) ==> hbit(line(bw(m.words(), b), l2)[j2].key, ld) != 1,
                forall|l2: int|
                    #![trigger line(bw(m.words(), nb), l2)]
                    0 <= l2 < LINES ==> line(bw(m.words(), b), l2).len() + line(bw(m.words(), nb), l2).len() <= CAP,
            decreases LINES - l,
        {
            let mut j: u64 = 0;
            loop
                invariant
                    pair_ok(blocks, m.words(), b, nb),
                    l < LINES,
                    ld < 64,
                    forall|c: u32|
                        #![trigger bw(m.words(), c)]
                        c != b && c != nb && blocks.owned(c) ==> bw(m.words(), c) == bw(w0, c),
                    bw(m.words(), b)[0] == bw(w0, b)[0],
                    bw(m.words(), b)[1] == bw(w0, b)[1],
                    bw(m.words(), nb)[0] == bw(w0, nb)[0],
                    bw(m.words(), nb)[1] == bw(w0, nb)[1],
                    forall|k: Key|
                        #![trigger bget(bw(m.words(), nb), k)]
                        bget(bw(m.words(), nb), k) is Some ==> bget(bw(m.words(), b), k) is None && hbit(k, ld) == 1,
                    forall|k: Key|
                        #![trigger bget(s0, k)]
                        bget(s0, k) == if bget(bw(m.words(), b), k) is Some { bget(bw(m.words(), b), k) } else {
                            bget(bw(m.words(), nb), k) },
                    forall|l2: int, j2: int|
                        #![trigger line(bw(m.words(), b), l2)[j2]]
                        0 <= l2 < l && has(bw(m.words(), b), l2, j2) ==> hbit(line(bw(m.words(), b), l2)[j2].key, ld) != 1,
                    forall|j2: int|
                        #![trigger line(bw(m.words(), b), l as int)[j2]]
                        0 <= j2 < j && j2 < line(bw(m.words(), b), l as int).len() ==> hbit(line(bw(m.words(), b), l as int)[j2].key, ld) != 1,
                    j <= line(bw(m.words(), b), l as int).len(),
                    forall|l2: int|
                        #![trigger line(bw(m.words(), nb), l2)]
                        0 <= l2 < LINES ==> line(bw(m.words(), b), l2).len() + line(bw(m.words(), nb), l2).len() <= CAP,
                ensures
                    pair_ok(blocks, m.words(), b, nb),
                    forall|c: u32|
                        #![trigger bw(m.words(), c)]
                        c != b && c != nb && blocks.owned(c) ==> bw(m.words(), c) == bw(w0, c),
                    bw(m.words(), b)[0] == bw(w0, b)[0],
                    bw(m.words(), b)[1] == bw(w0, b)[1],
                    bw(m.words(), nb)[0] == bw(w0, nb)[0],
                    bw(m.words(), nb)[1] == bw(w0, nb)[1],
                    forall|k: Key|
                        #![trigger bget(bw(m.words(), nb), k)]
                        bget(bw(m.words(), nb), k) is Some ==> bget(bw(m.words(), b), k) is None && hbit(k, ld) == 1,
                    forall|k: Key|
                        #![trigger bget(s0, k)]
                        bget(s0, k) == if bget(bw(m.words(), b), k) is Some { bget(bw(m.words(), b), k) } else {
                            bget(bw(m.words(), nb), k) },
                    forall|l2: int, j2: int|
                        #![trigger line(bw(m.words(), b), l2)[j2]]
                        0 <= l2 <= l && has(bw(m.words(), b), l2, j2) ==> hbit(line(bw(m.words(), b), l2)[j2].key, ld) != 1,
                    forall|l2: int|
                        #![trigger line(bw(m.words(), nb), l2)]
                        0 <= l2 < LINES ==> line(bw(m.words(), b), l2).len() + line(bw(m.words(), nb), l2).len() <= CAP,
                decreases line(bw(m.words(), b), l as int).len() - j,
            {
                let n = Lines::count(blocks, m, b, l);
                if j >= n {
                    break;
                }
                let k = Lines::key(blocks, m, b, l, j);
                let v = Lines::val(blocks, m, b, l, j);
                if (hash(k) >> ld) & 1u64 == 1u64 {
                    let ghost wa = m.words();
                    proof {
                        lemma_bget_present(bw(wa, b), l as int, j as int);
                        assert(line(bw(wa, nb), l as int).len() < CAP);
                    }
                    Self::insert_at(blocks, m, nb, l, k, v);
                    let ghost wb = m.words();
                    proof {
                        assert(bw(wb, b) == bw(wa, b));
                    }
                    Self::remove(blocks, m, b, l, j);
                    proof {
                        let wc = m.words();
                        assert(bw(wc, nb) == bw(wb, nb));
                        assert forall|k2: Key|
                            #![trigger bget(bw(wc, nb), k2)]
                            bget(bw(wc, nb), k2) is Some implies bget(bw(wc, b), k2) is None && hbit(k2, ld) == 1 by {
                            if k2 != k {
                                assert(bget(bw(wa, nb), k2) is Some);
                            }
                        }
                        assert forall|k2: Key| #![trigger bget(s0, k2)] bget(s0, k2) == if bget(bw(wc, b), k2) is Some {
                            bget(bw(wc, b), k2) } else { bget(bw(wc, nb), k2) } by {
                            if k2 != k {
                                assert(bget(s0, k2) == if bget(bw(wa, b), k2) is Some { bget(bw(wa, b), k2) } else {
                                    bget(bw(wa, nb), k2) });
                            } else {
                                assert(bget(s0, k2) == bget(bw(wa, b), k2));
                            }
                        }
                        let li = l as int;
                        assert forall|l2: int, j2: int|
                            #![trigger line(bw(wc, b), l2)[j2]]
                            0 <= l2 < l && has(bw(wc, b), l2, j2) implies hbit(line(bw(wc, b), l2)[j2].key, ld) != 1 by {
                            assert(line(bw(wc, b), l2) == line(bw(wa, b), l2));
                        }
                        assert forall|j2: int|
                            #![trigger line(bw(wc, b), li)[j2]]
                            0 <= j2 < j && j2 < line(bw(wc, b), li).len() implies hbit(line(bw(wc, b), li)[j2].key, ld) != 1 by {
                            assert(line(bw(wc, b), li)[j2] == line(bw(wa, b), li)[j2]);
                        }
                        assert forall|l2: int|
                            #![trigger line(bw(wc, nb), l2)]
                            0 <= l2 < LINES implies line(bw(wc, b), l2).len() + line(bw(wc, nb), l2).len() <= CAP by {
                            if l2 != li {
                                assert(line(bw(wc, b), l2) == line(bw(wa, b), l2));
                            }
                        }
                    }
                } else {
                    j += 1;
                }
            }
            l += 1;
        }
        proof {
            let w = m.words();
            assert forall|l2: int, j2: int| #![trigger line(bw(w, b), l2)[j2]] has(bw(w, b), l2, j2)
                implies hbit(line(bw(w, b), l2)[j2].key, ld) != 1 by {}
            assert forall|k: Key|
                #![trigger bget(bw(w, nb), k)]
                hbit(k, ld) == 1 implies bget(bw(w, nb), k) == bget(s0, k) && bget(bw(w, b), k) is None by {
                if bget(bw(w, b), k) is Some {
                    lemma_bget_some_position(bw(w, b), k);
                }
            }
            assert forall|k: Key|
                #![trigger bget(bw(w, b), k)]
                hbit(k, ld) != 1 implies bget(bw(w, b), k) == bget(s0, k) && bget(bw(w, nb), k) is None by {}
        }
    }
}


impl Bucket {
    /// Sets the bucket's local depth (header word 0); its entries and map are unchanged.
    pub fn set_depth<M: Mem>(blocks: &Blocks, m: &mut M, b: u32, depth: u32)
        requires
            io_ok(blocks, old(m).words(), b),
            bucket_wf(bw(old(m).words(), b)),
        ensures
            blocks.wf(final(m).words()),
            io_ok(blocks, final(m).words(), b),
            bucket_wf(bw(final(m).words(), b)),
            bw(final(m).words(), b)[0] == depth,
            bw(final(m).words(), b)[1] == bw(old(m).words(), b)[1],
            forall|c: u32|
                #![trigger bw(final(m).words(), c)]
                c != b && blocks.owned(c) ==> bw(final(m).words(), c) == bw(old(m).words(), c),
            forall|k: Key| #[trigger] bget(bw(final(m).words(), b), k) == bget(bw(old(m).words(), b), k),
            forall|l: int| 0 <= l < LINES ==> #[trigger] line(bw(final(m).words(), b), l) == line(bw(old(m).words(), b), l),
    {
        let ghost s0 = bw(m.words(), b);
        BlockIo::write(blocks, m, b, 0, depth);
        proof {
            let s1 = bw(m.words(), b);
            assert forall|l: int| 0 <= l < LINES implies #[trigger] line(s1, l) == line(s0, l) by {
                crate::bucket::lemma_line_frame(s0, 0, depth, l);
            }
            assert forall|l: int| #![trigger s1[lb(l)]] 0 <= l < LINES implies s1[lb(l)] <= CAP by {
                lemma_line_range(l, 0);
            }
            assert forall|k: Key| #[trigger] bget(s1, k) == bget(s0, k) by {
                assert(0 <= line1(k) < LINES) by {
                    assert((spec_hash(k) >> 32u64) % LINES < LINES);
                }
                assert(0 <= line2(k) < LINES) by {
                    assert(((spec_hash(k) >> 13u64) & 0x7FFFFu64) % LINES < LINES);
                }
            }
            assert(bucket_wf(s1)) by {
                assert forall|l: int, j: int| #![trigger line(s1, l)[j]] has(s1, l, j) implies has(s0, l, j) && line(s1, l)[j] == line(s0, l)[j] by {}
            }
        }
    }
}

} // verus!

#[cfg(test)]
mod tests {
    use super::Bucket;
    use crate::blocks::Blocks;
    use crate::bucket::{CAP, Key, LINES, Val};
    use crate::mem::VecMem;
    use std::collections::HashMap;

    fn rng(seed: &mut u64) -> u64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed
    }

    #[test]
    fn bucket_matches_a_hash_map() {
        let mut m = VecMem::new();
        let mut blocks = Blocks::format(&mut m).expect("format");
        let b = blocks.alloc(&mut m).expect("bucket");
        Bucket::format(&blocks, &mut m, b, 0, 0);
        let mut model: HashMap<Key, Val> = HashMap::new();
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut full = 0u32;
        for step in 0..20_000u64 {
            let r = rng(&mut seed);
            let key = Key {
                shard: (r % 3) as u32,
                vertex: ((r >> 8) % 4000) as u32,
                passage: 0,
            };
            let val = Val {
                stamp: step,
                part: (r >> 20) as u32 % 7,
                slot: (r >> 40) as u32,
            };
            let got = Bucket::get(&blocks, &m, b, key);
            assert_eq!(
                got.map(|(_, _, v)| v),
                model.get(&key).copied(),
                "get at step {step}"
            );
            match (got, r % 4) {
                (None, _) => {
                    if Bucket::insert(&blocks, &mut m, b, key, val) {
                        model.insert(key, val);
                    } else {
                        full += 1;
                    }
                }
                (Some((l, j, _)), 0) => {
                    Bucket::remove(&blocks, &mut m, b, l, j);
                    model.remove(&key);
                }
                (Some((l, j, _)), _) => {
                    Bucket::set(&blocks, &mut m, b, l, j, val);
                    model.insert(key, val);
                }
            }
        }
        assert!(full > 0, "the workload should fill some line pairs");
        // Two choices keep the bucket well loaded before a pair of lines runs out.
        let load = model.len() as f64 / (LINES * CAP) as f64;
        assert!(load > 0.7, "load {load}");
        for (k, v) in &model {
            assert_eq!(Bucket::get(&blocks, &m, b, *k).map(|(_, _, v)| v), Some(*v));
        }
    }
}
