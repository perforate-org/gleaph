//! The subject table of one index: an extendible-hashing directory over buckets.
//!
//! The directory is one owned block: word 0 is the global depth `g` and words `1..=2^g` name the
//! bucket of each hash slot (the low `g` bits of the key's hash). A bucket's word 0 is its local
//! depth, never above `g`. The table's abstract map [`tget`] reads the key's bucket through its slot,
//! so every operation is proved by what it does to one bucket and to the directory.

use crate::blocks::Blocks;
use crate::bucket::{BlockIo, DELETED, Key, Lines, Val};
#[cfg(verus_keep_ghost)]
use crate::bucket::{bw, io_ok, line, lines_wf};
use crate::clock::Clock;
use crate::mem::Mem;
use crate::subject_bucket::Bucket;
#[cfg(verus_keep_ghost)]
use crate::subject_bucket::{bucket_frame, hbit};
use crate::table_spec::hash;
#[cfg(verus_keep_ghost)]
use crate::table_spec::{bget, bucket_wf, has, spec_hash};
use vstd::prelude::*;

verus! {

/// Deepest directory: `1 + 2^13` words fit one block.
pub const MAX_DEPTH: u64 = 13;

/// Low `g` bits set.
pub open spec fn mask(g: u64) -> u64 {
    ((1u64 << g) - 1u64) as u64
}

/// The slot of hash `h` under global depth `g`.
pub open spec fn slot(h: u64, g: u64) -> u64 {
    h & mask(g)
}

/// Directory slots under global depth `g`: `2^g`.
pub open spec fn nslots(g: u64) -> u64 {
    1u64 << g
}

/// Global depth of the directory `d` (its word 0).
pub open spec fn depth(words: Seq<u32>, d: u32) -> u64 {
    bw(words, d)[0] as u64
}

/// Bucket named by directory slot `i` (word `1 + i`).
pub open spec fn dir_at(words: Seq<u32>, d: u32, i: int) -> u32 {
    bw(words, d)[1 + i]
}

/// Bucket that holds `k`: the one its hash's slot names.
pub open spec fn bucket_of(words: Seq<u32>, d: u32, k: Key) -> u32 {
    dir_at(words, d, slot(spec_hash(k), depth(words, d)) as int)
}

/// The table's abstract map.
pub open spec fn tget(words: Seq<u32>, d: u32, k: Key) -> Option<Val> {
    bget(bw(words, bucket_of(words, d, k)), k)
}

/// A slot's bucket is an owned, well-formed bucket other than the directory.
pub open spec fn slot_ok(blocks: &Blocks, words: Seq<u32>, d: u32, b: u32) -> bool {
    &&& blocks.owned(b)
    &&& b != d
    &&& io_ok(blocks, words, b)
    &&& bucket_wf(bw(words, b))
    &&& bw(words, b)[0] as u64 <= depth(words, d)
}

/// The table's invariant: an owned directory of depth at most [`MAX_DEPTH`] whose every slot
/// names a valid bucket ([`slot_ok`]).
pub open spec fn table_wf(blocks: &Blocks, words: Seq<u32>, d: u32) -> bool {
    &&& blocks.wf(words)
    &&& blocks.owned(d)
    &&& depth(words, d) <= MAX_DEPTH
    &&& forall|i: int|
        #![trigger dir_at(words, d, i)]
        0 <= i < nslots(depth(words, d)) ==> slot_ok(blocks, words, d, dir_at(words, d, i))
}

/// Block `c` is the directory or some slot's bucket.
pub open spec fn in_table(words: Seq<u32>, d: u32, c: u32) -> bool {
    c == d || exists|i: int|
        0 <= i < nslots(depth(words, d)) && #[trigger] dir_at(words, d, i) == c
}

/// A slot under depth `g` is below `2^g`, which is at most 8192.
pub proof fn lemma_slot_bound(h: u64, g: u64)
    requires
        g <= MAX_DEPTH,
    ensures
        slot(h, g) < nslots(g),
        nslots(g) <= 8192,
{
    assert(h & (((1u64 << g) - 1u64) as u64) < (1u64 << g)) by (bit_vector)
        requires
            g <= 13,
    ;
    assert((1u64 << g) <= 8192) by (bit_vector)
        requires
            g <= 13,
    ;
}

/// A bucket operation on `b` that keeps the bucket well formed and changes its map at `k` only
/// keeps the table well formed and changes the table's map at `k` only.
pub proof fn lemma_bucket_op(blocks: &Blocks, w0: Seq<u32>, w1: Seq<u32>, d: u32, b: u32, k: Key)
    requires
        table_wf(blocks, w0, d),
        b == bucket_of(w0, d, k),
        bucket_frame(blocks, w0, w1, b),
        forall|k2: Key| k2 != k ==> #[trigger] bget(bw(w1, b), k2) == bget(bw(w0, b), k2),
    ensures
        table_wf(blocks, w1, d),
        bw(w1, d) == bw(w0, d),
        bucket_of(w1, d, k) == b,
        forall|k2: Key| k2 != k ==> #[trigger] tget(w1, d, k2) == tget(w0, d, k2),
        forall|c: u32|
            #![trigger bw(w1, c)]
            c != b && blocks.owned(c) ==> bw(w1, c) == bw(w0, c),
{
    lemma_slot_bound(spec_hash(k), depth(w0, d));
    assert(dir_at(w0, d, slot(spec_hash(k), depth(w0, d)) as int) == b);
    assert(slot_ok(blocks, w0, d, b));
    assert(bw(w1, d) == bw(w0, d));
    assert forall|i: int|
        #![trigger dir_at(w1, d, i)]
        0 <= i < nslots(depth(w1, d)) implies slot_ok(blocks, w1, d, dir_at(w1, d, i)) by {
        let c = dir_at(w0, d, i);
        assert(dir_at(w1, d, i) == c);
        assert(slot_ok(blocks, w0, d, c));
        if c != b {
            assert(bw(w1, c) == bw(w0, c));
        }
    }
    assert forall|k2: Key| k2 != k implies #[trigger] tget(w1, d, k2) == tget(w0, d, k2) by {
        let c = bucket_of(w0, d, k2);
        assert(bucket_of(w1, d, k2) == c);
        lemma_slot_bound(spec_hash(k2), depth(w0, d));
        assert(slot_ok(blocks, w0, d, dir_at(w0, d, slot(spec_hash(k2), depth(w0, d)) as int)));
        if c != b {
            assert(bw(w1, c) == bw(w0, c));
        }
    }
}

/// A lower block number never has a later first word.
pub proof fn lemma_base_monotone_le(a: u32, b: u32)
    requires
        a <= b,
    ensures
        crate::blocks::base(a) <= crate::blocks::base(b),
{
    assert(a as int * 16384 <= b as int * 16384) by (nonlinear_arith)
        requires
            a <= b,
    ;
}

/// Under a deeper directory, a slot's bit `ld` is the hash's bit `ld`.
pub proof fn lemma_slot_bit(h: u64, g: u64, ld: u64)
    requires
        ld < g,
        g <= MAX_DEPTH,
    ensures
        (slot(h, g) >> ld) & 1u64 == (h >> ld) & 1u64,
{
    assert(((h & (((1u64 << g) - 1u64) as u64)) >> ld) & 1u64 == (h >> ld) & 1u64) by (bit_vector)
        requires
            ld < g,
            g <= 13,
    ;
}

/// Doubling the directory sends a hash to its old slot or that slot's copy above.
pub proof fn lemma_double_slot(h: u64, g: u64)
    requires
        g < MAX_DEPTH,
    ensures
        nslots((g + 1) as u64) == 2 * nslots(g),
        slot(h, (g + 1) as u64) == if (h >> g) & 1u64 == 1u64 {
            slot(h, g) + nslots(g)
        } else {
            slot(h, g) as int
        },
{
    let g1 = (g + 1) as u64;
    assert((1u64 << g1) == 2 * (1u64 << g)) by (bit_vector)
        requires
            g < 13,
            g1 == g + 1,
    ;
    assert((h & (((1u64 << g1) - 1u64) as u64)) == if (h >> g) & 1u64 == 1u64 {
        ((h & (((1u64 << g) - 1u64) as u64)) + (1u64 << g)) as u64
    } else {
        h & (((1u64 << g) - 1u64) as u64)
    }) by (bit_vector)
        requires
            g < 13,
            g1 == g + 1,
    ;
    lemma_slot_bound(h, g);
}

/// Every block owned before and outside the table before is still owned, still outside, and
/// unchanged.
#[verifier::opaque]
pub open spec fn outside_kept(b0: Blocks, w0: Seq<u32>, b1: Blocks, w1: Seq<u32>, d: u32) -> bool {
    forall|c: u32|
        #![trigger in_table(w0, d, c)]
        b0.owned(c) && !in_table(w0, d, c) ==> b1.owned(c) && !in_table(w1, d, c) && bw(w1, c) == bw(
            w0,
            c,
        )
}

/// The two states hold the same map.
#[verifier::opaque]
pub open spec fn same_map(w0: Seq<u32>, w1: Seq<u32>, d: u32) -> bool {
    forall|k: Key| #[trigger] tget(w1, d, k) == tget(w0, d, k)
}

/// [`outside_kept`] is reflexive.
pub proof fn lemma_outside_refl(b0: Blocks, w0: Seq<u32>, d: u32)
    ensures
        outside_kept(b0, w0, b0, w0, d),
{
    reveal(outside_kept);
}

/// [`same_map`] is reflexive.
pub proof fn lemma_same_map_refl(w0: Seq<u32>, d: u32)
    ensures
        same_map(w0, w0, d),
{
    reveal(same_map);
}

/// [`same_map`] at one key.
pub proof fn lemma_same_map_at(w0: Seq<u32>, w1: Seq<u32>, d: u32, k: Key)
    requires
        same_map(w0, w1, d),
    ensures
        tget(w1, d, k) == tget(w0, d, k),
{
    reveal(same_map);
}

/// [`same_map`] at every key.
pub proof fn lemma_same_map_all(w0: Seq<u32>, w1: Seq<u32>, d: u32)
    requires
        same_map(w0, w1, d),
    ensures
        forall|k: Key| #[trigger] tget(w1, d, k) == tget(w0, d, k),
{
    reveal(same_map);
}

/// [`same_map`] extends by a step that keeps every key's value.
pub proof fn lemma_same_map_trans(w0: Seq<u32>, w1: Seq<u32>, w2: Seq<u32>, d: u32)
    requires
        same_map(w0, w1, d),
        forall|k: Key| #[trigger] tget(w2, d, k) == tget(w1, d, k),
    ensures
        same_map(w0, w2, d),
{
    reveal(same_map);
}

/// A bucket operation inside the table keeps blocks outside the table.
pub proof fn lemma_outside_bucket_op(
    b0: Blocks,
    w0: Seq<u32>,
    ba: Blocks,
    wa: Seq<u32>,
    w1: Seq<u32>,
    d: u32,
    b: u32,
)
    requires
        outside_kept(b0, w0, ba, wa, d),
        bw(w1, d) == bw(wa, d),
        forall|c: u32| !in_table(wa, d, c) ==> c != b,
        forall|c: u32| #![trigger bw(w1, c)] c != b && ba.owned(c) ==> bw(w1, c) == bw(wa, c),
    ensures
        outside_kept(b0, w0, ba, w1, d),
{
    reveal(outside_kept);
    assert forall|c: u32|
        #![trigger in_table(w0, d, c)]
        b0.owned(c) && !in_table(w0, d, c) implies ba.owned(c) && !in_table(w1, d, c) && bw(w1, c) == bw(w0, c) by {
        assert(!in_table(wa, d, c));
        if in_table(w1, d, c) && c != d {
            let x = choose|x: int| 0 <= x < nslots(depth(w1, d)) && #[trigger] dir_at(w1, d, x) == c;
            assert(dir_at(wa, d, x) == c);
        }
    }
}

/// Frames compose: blocks kept from the first state to the second, and from the second to the
/// third, are kept from the first to the third.
pub proof fn lemma_outside_trans(
    b0: Blocks,
    w0: Seq<u32>,
    b1: Blocks,
    w1: Seq<u32>,
    b2: Blocks,
    w2: Seq<u32>,
    d: u32,
)
    requires
        outside_kept(b0, w0, b1, w1, d),
        outside_kept(b1, w1, b2, w2, d),
    ensures
        outside_kept(b0, w0, b2, w2, d),
{
    reveal(outside_kept);
    assert forall|c: u32|
        #![trigger in_table(w0, d, c)]
        b0.owned(c) && !in_table(w0, d, c) implies b2.owned(c) && !in_table(w2, d, c) && bw(w2, c) == bw(w0, c) by {
        assert(b1.owned(c) && !in_table(w1, d, c) && bw(w1, c) == bw(w0, c));
    }
}

/// A table whose blocks are unchanged, and still owned, is the same table.
pub proof fn lemma_table_transfer(b0: Blocks, w0: Seq<u32>, b1: Blocks, w1: Seq<u32>, d: u32)
    requires
        table_wf(&b0, w0, d),
        b1.wf(w1),
        forall|c: u32| #![trigger in_table(w0, d, c)] in_table(w0, d, c) ==> b1.owned(c) && bw(w1, c) == bw(w0, c),
    ensures
        table_wf(&b1, w1, d),
        forall|k: Key| #[trigger] tget(w1, d, k) == tget(w0, d, k),
        forall|c: u32| #[trigger] in_table(w1, d, c) == in_table(w0, d, c),
{
    assert(in_table(w0, d, d));
    assert(bw(w1, d) == bw(w0, d));
    assert forall|x: int|
        #![trigger dir_at(w1, d, x)]
        0 <= x < nslots(depth(w1, d)) implies slot_ok(&b1, w1, d, dir_at(w1, d, x)) by {
        let c = dir_at(w0, d, x);
        assert(in_table(w0, d, c));
        assert(slot_ok(&b0, w0, d, c));
    }
    assert forall|k: Key| #[trigger] tget(w1, d, k) == tget(w0, d, k) by {
        lemma_slot_bound(spec_hash(k), depth(w0, d));
        let x = slot(spec_hash(k), depth(w0, d)) as int;
        assert(in_table(w0, d, dir_at(w0, d, x)));
    }
    assert forall|c: u32| #[trigger] in_table(w1, d, c) == in_table(w0, d, c) by {
        if in_table(w0, d, c) && c != d {
            let x = choose|x: int| 0 <= x < nslots(depth(w0, d)) && #[trigger] dir_at(w0, d, x) == c;
            assert(dir_at(w1, d, x) == c);
        }
        if in_table(w1, d, c) && c != d {
            let x = choose|x: int| 0 <= x < nslots(depth(w1, d)) && #[trigger] dir_at(w1, d, x) == c;
            assert(dir_at(w0, d, x) == c);
        }
    }
}

/// Operations on one subject table, proved against [`tget`].
pub struct SubjectTable;

impl SubjectTable {
    /// The slot of `k` and its bucket.
    fn locate<M: Mem>(blocks: &Blocks, m: &M, d: u32, k: Key) -> (r: u32)
        requires
            table_wf(blocks, m.words(), d),
        ensures
            r == bucket_of(m.words(), d, k),
            slot_ok(blocks, m.words(), d, r),
    {
        let g = u64::from(BlockIo::read(blocks, m, d, 0));
        let h = hash(k);
        proof {
            lemma_slot_bound(h, g);
        }
        let i = h & ((1u64 << g) - 1u64);
        proof {
            assert(slot_ok(blocks, m.words(), d, dir_at(m.words(), d, i as int)));
        }
        BlockIo::read(blocks, m, d, 1 + i)
    }

    /// Creates an empty table: a directory of depth 0 and one empty bucket.
    #[verifier::rlimit(60)]
    pub fn create<M: Mem>(blocks: &mut Blocks, m: &mut M) -> (r: Option<u32>)
        requires
            old(blocks).wf(old(m).words()),
        ensures
            r is Some ==> table_wf(&*final(blocks), final(m).words(), r->0),
            r is Some ==> forall|k: Key| #[trigger] tget(final(m).words(), r->0, k) is None,
            r is Some ==> !old(blocks).owned(r->0),
            r is Some ==> forall|c: u32|
                #![trigger bw(final(m).words(), c)]
                old(blocks).owned(c) ==> final(blocks).owned(c) && !in_table(final(m).words(), r->0, c) && bw(
                    final(m).words(),
                    c,
                ) == bw(old(m).words(), c),
            r is None ==> final(blocks).wf(final(m).words()) && forall|c: u32|
                #![trigger bw(final(m).words(), c)]
                old(blocks).owned(c) ==> final(blocks).owned(c) && bw(final(m).words(), c) == bw(old(m).words(), c),
    {
        let ghost w0 = m.words();
        let ghost b0 = *blocks;
        let d = if let Some(d) = blocks.alloc(m) { d } else {
            proof {
                assert forall|c: u32| #![trigger bw(m.words(), c)] b0.owned(c) implies blocks.owned(c) && bw(m.words(), c) == bw(w0, c) by {
                    lemma_base_monotone_le(b0.high_water, blocks.high_water);
                    crate::bucket::lemma_bw_unchanged(b0, w0, m.words(), c);
                }
            }
            return None;
        };
        let ghost w1 = m.words();
        let ghost b1 = *blocks;
        let b = if let Some(b) = blocks.alloc(m) { b } else {
            proof {
                assert forall|c: u32| #![trigger bw(m.words(), c)] b0.owned(c) implies blocks.owned(c) && bw(m.words(), c) == bw(w0, c) by {
                    lemma_base_monotone_le(b0.high_water, b1.high_water);
                    lemma_base_monotone_le(b1.high_water, blocks.high_water);
                    crate::bucket::lemma_bw_unchanged(b0, w0, w1, c);
                    crate::bucket::lemma_bw_unchanged(b1, w1, m.words(), c);
                }
            }
            return None;
        };
        let ghost w2 = m.words();
        let ghost b2 = *blocks;
        Bucket::format(blocks, m, b, 0, 0);
        BlockIo::write(blocks, m, d, 0, 0);
        BlockIo::write(blocks, m, d, 1, b);
        proof {
            let w = m.words();
            assert(nslots(0) == 1) by (bit_vector);
            assert(dir_at(w, d, 0) == b);
            assert(slot_ok(blocks, w, d, b));
            assert forall|k: Key| #[trigger] tget(w, d, k) is None by {
                lemma_slot_bound(spec_hash(k), 0);
            }
            assert forall|c: u32|
                #![trigger bw(w, c)]
                b0.owned(c) implies blocks.owned(c) && !in_table(w, d, c) && bw(w, c) == bw(w0, c) by {
                lemma_base_monotone_le(b0.high_water, b1.high_water);
                lemma_base_monotone_le(b1.high_water, b2.high_water);
                crate::bucket::lemma_bw_unchanged(b0, w0, w1, c);
                crate::bucket::lemma_bw_unchanged(b1, w1, w2, c);
                assert(c != b && c != d);
                if in_table(w, d, c) {
                    let i = choose|i: int| 0 <= i < nslots(depth(w, d)) && #[trigger] dir_at(w, d, i) == c;
                }
            }
        }
        Some(d)
    }

    /// The bucket, position and value of `k`, if present.
    #[expect(clippy::manual_map, reason = "the match stays explicit so the verifier sees each arm")]
    pub fn get<M: Mem>(blocks: &Blocks, m: &M, d: u32, k: Key) -> (r: Option<(u32, u64, u64, Val)>)
        requires
            table_wf(blocks, m.words(), d),
        ensures
            match r {
                Some((b, l, j, v)) => b == bucket_of(m.words(), d, k) && has(
                    bw(m.words(), b),
                    l as int,
                    j as int,
                ) && line(bw(m.words(), b), l as int)[j as int].key == k && tget(m.words(), d, k)
                    == Some(v),
                None => tget(m.words(), d, k) is None,
            },
    {
        let b = Self::locate(blocks, m, d, k);
        match Bucket::get(blocks, m, b, k) {
            Some((l, j, v)) => Some((b, l, j, v)),
            None => None,
        }
    }

    /// Replaces the value of a present key at the position [`SubjectTable::get`] returned.
    #[expect(unused_variables, clippy::too_many_arguments, reason = "`d` and `k` name the table and key for the contract only.")]
    pub fn set<M: Mem>(blocks: &Blocks, m: &mut M, d: u32, k: Key, b: u32, l: u64, j: u64, v: Val)
        requires
            table_wf(blocks, old(m).words(), d),
            b == bucket_of(old(m).words(), d, k),
            has(bw(old(m).words(), b), l as int, j as int),
            line(bw(old(m).words(), b), l as int)[j as int].key == k,
        ensures
            table_wf(blocks, final(m).words(), d),
            bw(final(m).words(), d) == bw(old(m).words(), d),
            tget(final(m).words(), d, k) == Some(v),
            forall|k2: Key| k2 != k ==> #[trigger] tget(final(m).words(), d, k2) == tget(old(m).words(), d, k2),
            forall|c: u32|
                #![trigger bw(final(m).words(), c)]
                blocks.owned(c) && !in_table(old(m).words(), d, c) ==> bw(final(m).words(), c) == bw(old(m).words(), c),
            outside_kept(*blocks, old(m).words(), *blocks, final(m).words(), d),
    {
        let ghost w0 = m.words();
        proof {
            lemma_slot_bound(spec_hash(k), depth(w0, d));
        }
        Bucket::set(blocks, m, b, l, j, v);
        proof {
            lemma_bucket_op(blocks, w0, m.words(), d, b, k);
            Self::lemma_not_in_table(w0, d, b, k);
            let w1 = m.words();
            assert(outside_kept(*blocks, w0, *blocks, w1, d)) by {
                reveal(outside_kept);
                assert forall|c: u32|
                    #![trigger in_table(w0, d, c)]
                    blocks.owned(c) && !in_table(w0, d, c) implies blocks.owned(c) && !in_table(w1, d, c) && bw(w1, c) == bw(w0, c) by {
                    if in_table(w1, d, c) && c != d {
                        let x = choose|x: int| 0 <= x < nslots(depth(w1, d)) && #[trigger] dir_at(w1, d, x) == c;
                        assert(dir_at(w0, d, x) == c);
                    }
                }
            }
        }
    }

    /// Removes a present key at the position [`SubjectTable::get`] returned.
    #[allow(unused_variables, clippy::too_many_arguments, reason = "`d` and `k` name the table and key for the contract only.")]
    pub fn remove<M: Mem>(blocks: &Blocks, m: &mut M, d: u32, k: Key, b: u32, l: u64, j: u64)
        requires
            table_wf(blocks, old(m).words(), d),
            b == bucket_of(old(m).words(), d, k),
            has(bw(old(m).words(), b), l as int, j as int),
            line(bw(old(m).words(), b), l as int)[j as int].key == k,
        ensures
            table_wf(blocks, final(m).words(), d),
            bw(final(m).words(), d) == bw(old(m).words(), d),
            tget(final(m).words(), d, k) is None,
            forall|k2: Key| k2 != k ==> #[trigger] tget(final(m).words(), d, k2) == tget(old(m).words(), d, k2),
            forall|c: u32|
                #![trigger bw(final(m).words(), c)]
                blocks.owned(c) && !in_table(old(m).words(), d, c) ==> bw(final(m).words(), c) == bw(old(m).words(), c),
            outside_kept(*blocks, old(m).words(), *blocks, final(m).words(), d),
    {
        let ghost w0 = m.words();
        proof {
            lemma_slot_bound(spec_hash(k), depth(w0, d));
        }
        Bucket::remove(blocks, m, b, l, j);
        proof {
            lemma_bucket_op(blocks, w0, m.words(), d, b, k);
            Self::lemma_not_in_table(w0, d, b, k);
            let w1 = m.words();
            assert(outside_kept(*blocks, w0, *blocks, w1, d)) by {
                reveal(outside_kept);
                assert forall|c: u32|
                    #![trigger in_table(w0, d, c)]
                    blocks.owned(c) && !in_table(w0, d, c) implies blocks.owned(c) && !in_table(w1, d, c) && bw(w1, c) == bw(w0, c) by {
                    if in_table(w1, d, c) && c != d {
                        let x = choose|x: int| 0 <= x < nslots(depth(w1, d)) && #[trigger] dir_at(w1, d, x) == c;
                        assert(dir_at(w0, d, x) == c);
                    }
                }
            }
        }
    }

    #[verifier::rlimit(40)]
    /// Doubles the directory: slot `i + 2^g` becomes a copy of slot `i`, and the depth grows by one.
    /// The map, every bucket and every other block are unchanged.
    pub fn double<M: Mem>(blocks: &Blocks, m: &mut M, d: u32)
        requires
            table_wf(blocks, old(m).words(), d),
            depth(old(m).words(), d) < MAX_DEPTH,
        ensures
            table_wf(blocks, final(m).words(), d),
            depth(final(m).words(), d) == depth(old(m).words(), d) + 1,
            forall|k: Key| #[trigger] tget(final(m).words(), d, k) == tget(old(m).words(), d, k),
            forall|k: Key| #[trigger] bucket_of(final(m).words(), d, k) == bucket_of(old(m).words(), d, k),
            forall|c: u32|
                #![trigger bw(final(m).words(), c)]
                c != d && blocks.owned(c) ==> bw(final(m).words(), c) == bw(old(m).words(), c),
            forall|c: u32| #[trigger] in_table(final(m).words(), d, c) == in_table(old(m).words(), d, c),
    {
        let ghost w0 = m.words();
        let g = u64::from(BlockIo::read(blocks, m, d, 0));
        proof {
            lemma_slot_bound(0, g);
            lemma_double_slot(0, g);
            assert((1u64 << g) <= 4096) by (bit_vector)
                requires
                    g < 13,
            ;
        }
        let n: u64 = 1u64 << g;
        let mut i: u64 = 0;
        while i < n
            invariant
                blocks.wf(m.words()),
                blocks.owned(d),
                n == nslots(g),
                n <= 4096,
                g == depth(w0, d),
                i <= n,
                bw(m.words(), d)[0] == bw(w0, d)[0],
                forall|c: u32|
                    #![trigger bw(m.words(), c)]
                    c != d && blocks.owned(c) ==> bw(m.words(), c) == bw(w0, c),
                forall|x: int| #![trigger dir_at(m.words(), d, x)] 0 <= x < n ==> dir_at(m.words(), d, x) == dir_at(w0, d, x),
                forall|x: int| #![trigger dir_at(m.words(), d, x)] n <= x < n + i ==> dir_at(m.words(), d, x) == dir_at(w0, d, x - n),
            decreases n - i,
        {
            let b = BlockIo::read(blocks, m, d, 1 + i);
            let ghost wp = m.words();
            BlockIo::write(blocks, m, d, 1 + n + i, b);
            proof {
                let w = m.words();
                assert forall|x: int| #![trigger dir_at(w, d, x)] 0 <= x < n implies dir_at(w, d, x) == dir_at(w0, d, x) by {
                    assert(dir_at(w, d, x) == dir_at(wp, d, x));
                }
                assert forall|x: int| #![trigger dir_at(w, d, x)] n <= x < n + i + 1 implies dir_at(w, d, x) == dir_at(w0, d, x - n) by {
                    if x < n + i {
                        assert(dir_at(w, d, x) == dir_at(wp, d, x));
                    } else {
                        assert(dir_at(wp, d, x - n) == dir_at(w0, d, x - n));
                    }
                }
            }
            i += 1;
        }
        let ghost wl = m.words();
        BlockIo::write(blocks, m, d, 0, (g + 1) as u32);
        proof {
            let w = m.words();
            let g1 = (g + 1) as u64;
            assert(depth(w, d) == g1);
            assert forall|x: int|
                #![trigger dir_at(w, d, x)]
                0 <= x < nslots(g1) implies dir_at(w, d, x) == dir_at(w0, d, if x < n { x } else { x - n }) by {
                assert(dir_at(w, d, x) == dir_at(wl, d, x));
            }
            assert forall|x: int|
                #![trigger dir_at(w, d, x)]
                0 <= x < nslots(g1) implies slot_ok(blocks, w, d, dir_at(w, d, x)) by {
                let y = if x < n { x } else { x - n };
                let c = dir_at(w0, d, y);
                assert(slot_ok(blocks, w0, d, c));
                assert(bw(w, c) == bw(w0, c));
            }
            assert forall|k: Key| #[trigger] bucket_of(w, d, k) == bucket_of(w0, d, k) by {
                lemma_double_slot(spec_hash(k), g);
                lemma_slot_bound(spec_hash(k), g);
            }
            assert forall|k: Key| #[trigger] tget(w, d, k) == tget(w0, d, k) by {
                lemma_double_slot(spec_hash(k), g);
                lemma_slot_bound(spec_hash(k), g);
                let c = bucket_of(w0, d, k);
                assert(bucket_of(w, d, k) == c);
                assert(slot_ok(blocks, w0, d, c));
                assert(bw(w, c) == bw(w0, c));
            }
            assert forall|c: u32| #[trigger] in_table(w, d, c) == in_table(w0, d, c) by {
                if in_table(w0, d, c) && c != d {
                    let x = choose|x: int| 0 <= x < nslots(depth(w0, d)) && #[trigger] dir_at(w0, d, x) == c;
                    assert(dir_at(w, d, x) == c);
                }
                if in_table(w, d, c) && c != d {
                    let x = choose|x: int| 0 <= x < nslots(depth(w, d)) && #[trigger] dir_at(w, d, x) == c;
                    let y = if x < n { x } else { x - n };
                    assert(dir_at(w0, d, y) == c);
                }
            }
        }
    }

    /// The allocator's frame keeps a table well formed and its map unchanged.
    proof fn lemma_alloc_keeps(b0: Blocks, b1: Blocks, w0: Seq<u32>, w1: Seq<u32>, d: u32)
        requires
            table_wf(&b0, w0, d),
            b1.wf(w1),
            b0.unchanged_owned(w0, w1),
            w1.len() >= w0.len(),
            forall|c: u32| b0.owned(c) ==> #[trigger] b1.owned(c),
        ensures
            table_wf(&b1, w1, d),
            forall|k: Key| #[trigger] tget(w1, d, k) == tget(w0, d, k),
            forall|c: u32| #![trigger bw(w1, c)] b0.owned(c) ==> bw(w1, c) == bw(w0, c),
            forall|c: u32| #[trigger] in_table(w1, d, c) == in_table(w0, d, c),
    {
        assert forall|c: u32| #![trigger bw(w1, c)] b0.owned(c) implies bw(w1, c) == bw(w0, c) by {
            crate::bucket::lemma_bw_unchanged(b0, w0, w1, c);
        }
        assert(bw(w1, d) == bw(w0, d));
        assert forall|x: int|
            #![trigger dir_at(w1, d, x)]
            0 <= x < nslots(depth(w1, d)) implies slot_ok(&b1, w1, d, dir_at(w1, d, x)) by {
            let c = dir_at(w0, d, x);
            assert(slot_ok(&b0, w0, d, c));
            assert(bw(w1, c) == bw(w0, c));
        }
        assert forall|k: Key| #[trigger] tget(w1, d, k) == tget(w0, d, k) by {
            lemma_slot_bound(spec_hash(k), depth(w0, d));
            let c = bucket_of(w0, d, k);
            assert(slot_ok(&b0, w0, d, c));
        }
        assert forall|c: u32| #[trigger] in_table(w1, d, c) == in_table(w0, d, c) by {
            if in_table(w0, d, c) && c != d {
                let x = choose|x: int| 0 <= x < nslots(depth(w0, d)) && #[trigger] dir_at(w0, d, x) == c;
                assert(dir_at(w1, d, x) == c);
            }
            if in_table(w1, d, c) && c != d {
                let x = choose|x: int| 0 <= x < nslots(depth(w1, d)) && #[trigger] dir_at(w1, d, x) == c;
                assert(dir_at(w0, d, x) == c);
            }
        }
    }

    /// Splits the bucket of `k` in two by hash bit `ld` (its local depth), doubling the directory
    /// first when the bucket is as deep as it. `false` when nothing could be split (the directory is
    /// at its deepest, or memory cannot grow); the map is unchanged either way.
    #[verifier::rlimit(200)]
    #[verifier::spinoff_prover]
    pub fn split<M: Mem>(blocks: &mut Blocks, m: &mut M, d: u32, k: Key) -> (ok: bool)
        requires
            table_wf(&*old(blocks), old(m).words(), d),
        ensures
            table_wf(&*final(blocks), final(m).words(), d),
            forall|k2: Key| #[trigger] tget(final(m).words(), d, k2) == tget(old(m).words(), d, k2),
            outside_kept(*old(blocks), old(m).words(), *final(blocks), final(m).words(), d),
    {
        let ghost w0 = m.words();
        let ghost b0 = *blocks;
        let b = Self::locate(blocks, m, d, k);
        let ld = u64::from(BlockIo::read(blocks, m, b, 0));
        let g0 = u64::from(BlockIo::read(blocks, m, d, 0));
        if ld >= g0 {
            if g0 >= MAX_DEPTH {
                proof {
                    lemma_outside_refl(b0, w0, d);
                }
                return false;
            }
            Self::double(blocks, m, d);
        }
        let ghost w1 = m.words();
        proof {
            // Doubling touched only the directory, so blocks outside the table are as they were.
            assert(outside_kept(b0, w0, b0, w1, d)) by {
                reveal(outside_kept);
                assert forall|c: u32|
                    #![trigger in_table(w0, d, c)]
                    b0.owned(c) && !in_table(w0, d, c) implies b0.owned(c) && !in_table(w1, d, c) && bw(w1, c) == bw(w0, c) by {
                    assert(c != d);
                }
            }
        }
        proof {
            // b is still k's bucket, now strictly shallower than the directory.
            assert(bucket_of(w1, d, k) == b);
            assert(bw(w1, b) == bw(w0, b));
            lemma_slot_bound(spec_hash(k), depth(w0, d));
            if ld >= g0 {
                lemma_double_slot(spec_hash(k), g0);
            }
        }
        let g = u64::from(BlockIo::read(blocks, m, d, 0));
        let nb = if let Some(nb) = blocks.alloc(m) { nb } else {
            proof {
                Self::lemma_alloc_keeps(b0, *blocks, w1, m.words(), d);
                let wf = m.words();
                assert(outside_kept(b0, w1, *blocks, wf, d)) by {
                    reveal(outside_kept);
                    assert forall|c: u32|
                        #![trigger in_table(w1, d, c)]
                        b0.owned(c) && !in_table(w1, d, c) implies blocks.owned(c) && !in_table(wf, d, c) && bw(wf, c) == bw(w1, c) by {}
                }
                lemma_outside_trans(b0, w0, b0, w1, *blocks, wf, d);
            }
            return false;
        };
        let ghost w2 = m.words();
        let ghost b2 = *blocks;
        proof {
            Self::lemma_alloc_keeps(b0, b2, w1, w2, d);
        }
        Bucket::format(blocks, m, nb, (ld + 1) as u32, 0);
        let ghost w3 = m.words();
        Bucket::set_depth(blocks, m, b, (ld + 1) as u32);
        let ghost w4 = m.words();
        proof {
            assert forall|l: int| 0 <= l < crate::bucket::LINES implies #[trigger] line(bw(w4, nb), l).len() == 0 by {
                assert(bw(w4, nb) == bw(w3, nb));
            }
        }
        Bucket::move_half(blocks, m, b, nb, ld);
        let ghost w5 = m.words();
        let n: u64 = 1u64 << g;
        proof {
            lemma_slot_bound(0, g);
        }
        let mut i: u64 = 0;
        while i < n
            invariant
                blocks.wf(m.words()),
                blocks.owned(d),
                blocks.owned(b),
                blocks.owned(nb),
                d != b && d != nb && b != nb,
                n == nslots(g),
                n <= 8192,
                g == depth(w5, d),
                g <= MAX_DEPTH,
                ld < g,
                i <= n,
                bw(m.words(), d)[0] == bw(w5, d)[0],
                forall|c: u32|
                    #![trigger bw(m.words(), c)]
                    c != d && blocks.owned(c) ==> bw(m.words(), c) == bw(w5, c),
                forall|x: int|
                    #![trigger dir_at(m.words(), d, x)]
                    0 <= x < i ==> dir_at(m.words(), d, x) == if dir_at(w5, d, x) == b && ((x as u64) >> ld) & 1u64 == 1u64 {
                        nb } else { dir_at(w5, d, x) },
                forall|x: int| #![trigger dir_at(m.words(), d, x)] i <= x < n ==> dir_at(m.words(), d, x) == dir_at(w5, d, x),
            decreases n - i,
        {
            let c = BlockIo::read(blocks, m, d, 1 + i);
            let ghost wp = m.words();
            if c == b && (i >> ld) & 1u64 == 1u64 {
                BlockIo::write(blocks, m, d, 1 + i, nb);
            }
            proof {
                let w = m.words();
                assert(c == dir_at(wp, d, i as int));
                assert(dir_at(wp, d, i as int) == dir_at(w5, d, i as int));
                assert forall|x: int| #![trigger dir_at(w, d, x)] 0 <= x < n && x != i implies dir_at(w, d, x) == dir_at(wp, d, x) by {}
                assert(dir_at(w, d, i as int) == if dir_at(w5, d, i as int) == b && (i >> ld) & 1u64 == 1u64 { nb } else { dir_at(w5, d, i as int) });
            }
            i += 1;
        }
        proof {
            let w6 = m.words();
            let b6 = *blocks;
            let g1 = g;
            assert(bw(w5, d) == bw(w1, d));
            assert(depth(w6, d) == g1);
            assert(bw(w6, b) == bw(w5, b));
            assert(bw(w6, nb) == bw(w5, nb));
            // The slots that pointed at b now point at b or nb by bit ld; nothing else moved.
            assert forall|x: int|
                #![trigger dir_at(w6, d, x)]
                0 <= x < nslots(g1) implies slot_ok(&b6, w6, d, dir_at(w6, d, x)) by {
                let c = dir_at(w1, d, x);
                assert(slot_ok(&b0, w1, d, c) || slot_ok(&*old(blocks), w1, d, c)) by {
                    assert(table_wf(&b2, w2, d));
                    assert(dir_at(w2, d, x) == c);
                }
                assert(slot_ok(&b2, w2, d, c)) by {
                    assert(dir_at(w2, d, x) == c);
                }
                if c != b {
                    assert(c != nb);
                    assert(bw(w6, c) == bw(w2, c));
                }
            }
            assert forall|k2: Key| #[trigger] tget(w6, d, k2) == tget(w0, d, k2) by {
                let h = spec_hash(k2);
                lemma_slot_bound(h, g1);
                let x = slot(h, g1) as int;
                let c = dir_at(w2, d, x);
                assert(slot_ok(&b2, w2, d, c));
                assert(tget(w2, d, k2) == tget(w0, d, k2));
                if c == b {
                    lemma_slot_bit(h, g1, ld);
                } else {
                    assert(c != nb);
                    assert(bw(w6, c) == bw(w2, c));
                }
            }
            assert forall|c: u32|
                #![trigger bw(w6, c)]
                old(blocks).owned(c) && !in_table(w0, d, c) implies b6.owned(c) && !in_table(w6, d, c) && bw(w6, c) == bw(w0, c) by {
                assert(!in_table(w2, d, c));
                assert(c != b) by {
                    assert(bw(w2, d) == bw(w1, d));
                    assert(bucket_of(w2, d, k) == b);
                    lemma_slot_bound(spec_hash(k), g1);
                    let x = slot(spec_hash(k), g1) as int;
                    assert(dir_at(w2, d, x) == b);
                }
                assert(c != nb);
                assert(bw(w2, c) == bw(w0, c));
                if in_table(w6, d, c) {
                    let x = choose|x: int| 0 <= x < nslots(depth(w6, d)) && #[trigger] dir_at(w6, d, x) == c;
                    assert(dir_at(w2, d, x) == c);
                }
            }
            assert(outside_kept(b0, w0, b6, w6, d)) by {
                reveal(outside_kept);
            }
        }

        true
    }

    /// Inserts an absent key, splitting its bucket (at most `MAX_DEPTH + 1` times) until it fits.
    /// `false` (with the map unchanged) only when the directory is at its deepest or memory cannot
    /// grow.
    #[verifier::rlimit(200)]
    #[verifier::spinoff_prover]
    pub fn insert<M: Mem>(blocks: &mut Blocks, m: &mut M, d: u32, k: Key, v: Val) -> (ok: bool)
        requires
            table_wf(&*old(blocks), old(m).words(), d),
            tget(old(m).words(), d, k) is None,
        ensures
            table_wf(&*final(blocks), final(m).words(), d),
            tget(final(m).words(), d, k) == if ok { Some(v) } else { None },
            forall|k2: Key| k2 != k ==> #[trigger] tget(final(m).words(), d, k2) == tget(old(m).words(), d, k2),
            outside_kept(*old(blocks), old(m).words(), *final(blocks), final(m).words(), d),
    {
        let ghost w0 = m.words();
        let ghost b0 = *blocks;
        proof {
            lemma_outside_refl(b0, w0, d);
            lemma_same_map_refl(w0, d);
        }
        let mut tries: u64 = 0;
        loop
            invariant
                table_wf(&*blocks, m.words(), d),
                same_map(w0, m.words(), d),
                outside_kept(b0, w0, *blocks, m.words(), d),
                tget(w0, d, k) is None,
                b0 == *old(blocks),
                w0 == old(m).words(),
                tries <= MAX_DEPTH + 1,
            decreases MAX_DEPTH + 1 - tries,
        {
            let ghost wa = m.words();
            let ghost ba = *blocks;
            let b = Self::locate(blocks, m, d, k);
            proof {
                lemma_same_map_at(w0, wa, d, k);
            }
            if Bucket::insert(blocks, m, b, k, v) {
                proof {
                    Self::lemma_insert_done(b0, w0, ba, wa, m.words(), d, b, k, v);
                }
                return true;
            }
            if tries > MAX_DEPTH {
                proof {
                    lemma_same_map_all(w0, wa, d);
                }
                return false;
            }
            let split = Self::split(blocks, m, d, k);
            proof {
                lemma_outside_trans(b0, w0, ba, wa, *blocks, m.words(), d);
                lemma_same_map_trans(w0, wa, m.words(), d);
            }
            if !split {
                proof {
                    lemma_same_map_all(w0, m.words(), d);
                }
                return false;
            }
            tries += 1;
        }
    }

    /// What a successful bucket insert during [`SubjectTable::insert`] establishes.
    proof fn lemma_insert_done(
        b0: Blocks,
        w0: Seq<u32>,
        ba: Blocks,
        wa: Seq<u32>,
        w1: Seq<u32>,
        d: u32,
        b: u32,
        k: Key,
        v: Val,
    )
        requires
            table_wf(&ba, wa, d),
            same_map(w0, wa, d),
            outside_kept(b0, w0, ba, wa, d),
            b == bucket_of(wa, d, k),
            bucket_frame(&ba, wa, w1, b),
            bget(bw(w1, b), k) == Some(v),
            forall|k2: Key| k2 != k ==> #[trigger] bget(bw(w1, b), k2) == bget(bw(wa, b), k2),
        ensures
            table_wf(&ba, w1, d),
            tget(w1, d, k) == Some(v),
            forall|k2: Key| k2 != k ==> #[trigger] tget(w1, d, k2) == tget(w0, d, k2),
            outside_kept(b0, w0, ba, w1, d),
    {
        lemma_bucket_op(&ba, wa, w1, d, b, k);
        Self::lemma_not_in_table(wa, d, b, k);
        lemma_outside_bucket_op(b0, w0, ba, wa, w1, d, b);
        reveal(same_map);
    }

    /// Records `v` for `k`, replacing a present value or inserting an absent one. `false` (with the
    /// map unchanged) only when an insert cannot split further.
    pub fn put<M: Mem>(blocks: &mut Blocks, m: &mut M, d: u32, k: Key, v: Val) -> (ok: bool)
        requires
            table_wf(&*old(blocks), old(m).words(), d),
        ensures
            table_wf(&*final(blocks), final(m).words(), d),
            tget(final(m).words(), d, k) == if ok { Some(v) } else { tget(old(m).words(), d, k) },
            forall|k2: Key| k2 != k ==> #[trigger] tget(final(m).words(), d, k2) == tget(old(m).words(), d, k2),
            outside_kept(*old(blocks), old(m).words(), *final(blocks), final(m).words(), d),
    {
        let ghost b0 = *blocks;
        let ghost w0 = m.words();
        match Self::get(blocks, m, d, k) {
            Some((b, l, j, _)) => {
                Self::set(blocks, m, d, k, b, l, j, v);
                proof {
                    Self::lemma_not_in_table(w0, d, b, k);
                    reveal(outside_kept);
                    assert forall|c: u32|
                        #![trigger in_table(w0, d, c)]
                        b0.owned(c) && !in_table(w0, d, c) implies blocks.owned(c) && !in_table(m.words(), d, c)
                            && bw(m.words(), c) == bw(w0, c) by {
                        if in_table(m.words(), d, c) && c != d {
                            let x = choose|x: int|
                                0 <= x < nslots(depth(m.words(), d)) && #[trigger] dir_at(m.words(), d, x) == c;
                            assert(dir_at(w0, d, x) == c);
                        }
                    }
                }
                true
            },
            None => Self::insert(blocks, m, d, k, v),
        }
    }

    /// The clock the table holds for `k`: its stamp and whether it has a live row.
    #[expect(clippy::manual_map, reason = "the match stays explicit so the verifier sees each arm")]
    pub fn clock_of<M: Mem>(blocks: &Blocks, m: &M, d: u32, k: Key) -> (r: Option<Clock>)
        requires
            table_wf(blocks, m.words(), d),
        ensures
            r == match tget(m.words(), d, k) {
                Some(v) => Some(Clock { stamp: v.stamp, live: v.part != DELETED }),
                None => None,
            },
    {
        match Self::get(blocks, m, d, k) {
            Some((_, _, _, v)) => Some(Clock { stamp: v.stamp, live: v.part != DELETED }),
            None => None,
        }
    }

    /// The number of directory slots.
    pub fn slots<M: Mem>(blocks: &Blocks, m: &M, d: u32) -> (r: u64)
        requires
            table_wf(blocks, m.words(), d),
        ensures
            r == nslots(depth(m.words(), d)),
    {
        let g = u64::from(BlockIo::read(blocks, m, d, 0));
        proof {
            assert(1u64 << g <= 8192u64) by (bit_vector)
                requires
                    g <= 13u64,
            ;
        }
        1u64 << g
    }

    /// The entries of the bucket at slot `x`, when `x` is the first slot naming that bucket
    /// (below `2^local depth`), so a pass over every slot visits each bucket once. What a caller
    /// does with them goes through [`SubjectTable::get`] again.
    pub fn entries_at<M: Mem>(blocks: &Blocks, m: &M, d: u32, x: u64) -> (r: Vec<(Key, Val)>)
        requires
            table_wf(blocks, m.words(), d),
            x < nslots(depth(m.words(), d)),
    {
        proof {
            lemma_slot_bound(0, depth(m.words(), d));
        }
        let b = BlockIo::read(blocks, m, d, 1 + x);
        proof {
            assert(slot_ok(blocks, m.words(), d, dir_at(m.words(), d, x as int)));
        }
        let ld = u64::from(BlockIo::read(blocks, m, b, 0));
        let mut out: Vec<(Key, Val)> = Vec::new();
        if ld < 64 && x >= (1u64 << ld) {
            return out;
        }
        let mut l: u64 = 0;
        while l < crate::bucket::LINES
            invariant
                io_ok(blocks, m.words(), b),
            decreases crate::bucket::LINES - l,
        {
            let n = Lines::count(blocks, m, b, l);
            let mut j: u64 = 0;
            while j < n
                invariant
                    io_ok(blocks, m.words(), b),
                    l < crate::bucket::LINES,
                    n <= crate::bucket::CAP,
                decreases n - j,
            {
                let v = Lines::val(blocks, m, b, l, j);
                out.push((Lines::key(blocks, m, b, l, j), v));
                j += 1;
            }
            l += 1;
        }
        out
    }

    /// The key's bucket is in the table, so blocks outside the table are not it.
    proof fn lemma_not_in_table(w: Seq<u32>, d: u32, b: u32, k: Key)
        requires
            depth(w, d) <= MAX_DEPTH,
            b == bucket_of(w, d, k),
        ensures
            forall|c: u32| !in_table(w, d, c) ==> c != b,
    {
        lemma_slot_bound(spec_hash(k), depth(w, d));
        let i = slot(spec_hash(k), depth(w, d)) as int;
        assert(dir_at(w, d, i) == b);
    }
}

} // verus!

#[cfg(test)]
mod tests {
    use super::SubjectTable;
    use crate::blocks::Blocks;
    use crate::bucket::{Key, Val};
    use crate::mem::VecMem;
    use std::collections::HashMap;

    fn rng(seed: &mut u64) -> u64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed
    }

    #[test]
    fn table_matches_a_hash_map_through_splits() {
        let mut m = VecMem::new();
        let mut blocks = Blocks::format(&mut m).expect("format");
        let d = SubjectTable::create(&mut blocks, &mut m).expect("create");
        let mut model: HashMap<Key, Val> = HashMap::new();
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        for step in 0..60_000u64 {
            let r = rng(&mut seed);
            let key = Key {
                shard: (r % 5) as u32,
                vertex: ((r >> 8) % 30_000) as u32,
                passage: 0,
            };
            let val = Val {
                stamp: step,
                part: (r >> 24) as u32 % 11,
                slot: (r >> 40) as u32,
            };
            let got = SubjectTable::get(&blocks, &m, d, key);
            assert_eq!(
                got.map(|(_, _, _, v)| v),
                model.get(&key).copied(),
                "step {step}"
            );
            match (got, r % 8) {
                (None, _) => {
                    assert!(
                        SubjectTable::insert(&mut blocks, &mut m, d, key, val),
                        "insert failed at {step}"
                    );
                    model.insert(key, val);
                }
                (Some((b, l, j, _)), 0) => {
                    SubjectTable::remove(&blocks, &mut m, d, key, b, l, j);
                    model.remove(&key);
                }
                (Some((b, l, j, _)), _) => {
                    SubjectTable::set(&blocks, &mut m, d, key, b, l, j, val);
                    model.insert(key, val);
                }
            }
        }
        let depth = m.words[(d as usize) * 16384];
        assert!(
            depth >= 4,
            "the table should have split well past one bucket (depth {depth})"
        );
        for (k, v) in &model {
            assert_eq!(
                SubjectTable::get(&blocks, &m, d, *k).map(|(_, _, _, v)| v),
                Some(*v)
            );
        }
        // Space: live entries per bucket block.
        let buckets = blocks.high_water as usize - 2;
        let per_bucket = model.len() as f64 / buckets as f64;
        eprintln!(
            "{} keys, {} buckets, {:.0} keys per bucket, depth {}",
            model.len(),
            buckets,
            per_bucket,
            depth
        );
    }
}
