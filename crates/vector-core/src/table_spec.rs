//! The abstract subject map of one bucket, and the facts about line search it rests on.
//!
//! A key may live in one of two lines of its bucket ([`line1`], [`line2`]). [`bget`] looks in the
//! first, then the second, so it is a deterministic function of the block's words: the bucket's
//! abstract map. [`bucket_wf`] adds that every entry sits in one of its two lines and that no key
//! appears twice, which makes every operation's effect on [`bget`] exact.

use crate::bucket::Key;
#[cfg(verus_keep_ghost)]
use crate::bucket::{Entry, LINES, Val, line, lines_wf};
use vstd::prelude::*;

verus! {

/// First multiplier of splitmix64's finalizer ([`mix`]).
pub const MIX1: u64 = 0xbf58_476d_1ce4_e5b9;

/// Second multiplier of splitmix64's finalizer ([`mix`]).
pub const MIX2: u64 = 0x94d0_49bb_1331_11eb;

/// splitmix64's finalizer: every input bit reaches every output bit.
pub open spec fn mix(x: u64) -> u64 {
    let a = x ^ (x >> 30u64);
    let b = (a as u128 * MIX1 as u128) as u64;
    let c = b ^ (b >> 27u64);
    let d = (c as u128 * MIX2 as u128) as u64;
    d ^ (d >> 31u64)
}

/// The key's hash: [`mix`] of shard and vertex packed into one `u64`, with the passage folded in
/// through a second [`mix`] so a vertex's passages spread over the table.
pub open spec fn spec_hash(k: Key) -> u64 {
    mix((((k.shard as u64) << 32u64) | (k.vertex as u64)) ^ mix(k.passage as u64))
}

/// The key's hash ([`spec_hash`]): its low bits pick the directory slot, and bits 13 and up
/// pick the two bucket lines.
#[must_use]
pub fn hash(k: Key) -> (h: u64)
    ensures
        h == spec_hash(k),
{
    mix_exec(((u64::from(k.shard) << 32u64) | u64::from(k.vertex)) ^ mix_exec(u64::from(k.passage)))
}

/// [`mix`], executable.
fn mix_exec(x: u64) -> (r: u64)
    ensures
        r == mix(x),
{
    let a = x ^ (x >> 30u64);
    proof {
        assert(a as u128 * MIX1 as u128 <= u128::MAX) by (nonlinear_arith);
    }
    let b = (u128::from(a) * u128::from(MIX1)) as u64;
    let c = b ^ (b >> 27u64);
    proof {
        assert(c as u128 * MIX2 as u128 <= u128::MAX) by (nonlinear_arith);
    }
    let d = (u128::from(c) * u128::from(MIX2)) as u64;
    d ^ (d >> 31u64)
}

/// The key's first candidate line (hash bits 32..63; buckets use bits 0..12).
pub open spec fn line1(k: Key) -> int {
    ((spec_hash(k) >> 32u64) % LINES) as int
}

/// The key's second candidate line (hash bits 13..31).
pub open spec fn line2(k: Key) -> int {
    (((spec_hash(k) >> 13u64) & 0x7FFFFu64) % LINES) as int
}

/// The value of the first entry of `seq` with key `k`.
pub open spec fn line_find(seq: Seq<Entry>, k: Key) -> Option<Val>
    decreases seq.len(),
{
    if seq.len() == 0 {
        None
    } else if seq[0].key == k {
        Some(seq[0].val)
    } else {
        line_find(seq.drop_first(), k)
    }
}

/// The bucket's abstract map.
pub open spec fn bget(s: Seq<u32>, k: Key) -> Option<Val> {
    match line_find(line(s, line1(k)), k) {
        Some(v) => Some(v),
        None => line_find(line(s, line2(k)), k),
    }
}

/// Line `l` of block contents `s` has an entry `j`.
pub open spec fn has(s: Seq<u32>, l: int, j: int) -> bool {
    0 <= l < LINES && 0 <= j < line(s, l).len()
}

/// The bucket's invariant: well-formed lines, every entry in one of its key's two lines, and
/// no key held twice.
pub open spec fn bucket_wf(s: Seq<u32>) -> bool {
    &&& lines_wf(s)
    &&& forall|l: int, j: int|
        #![trigger line(s, l)[j]]
        has(s, l, j) ==> (l == line1(line(s, l)[j].key) || l == line2(line(s, l)[j].key))
    &&& forall|l1: int, j1: int, l2: int, j2: int|
        #![trigger line(s, l1)[j1], line(s, l2)[j2]]
        has(s, l1, j1) && has(s, l2, j2) && line(s, l1)[j1].key == line(s, l2)[j2].key ==> l1 == l2
            && j1 == j2
}

/// `line_find` is the value at the unique matching index, or nothing when no index matches.
pub proof fn lemma_line_find(seq: Seq<Entry>, k: Key)
    ensures
        (forall|j: int| 0 <= j < seq.len() ==> #[trigger] seq[j].key != k) ==> line_find(seq, k)
            is None,
        forall|j: int|
            #![trigger seq[j]]
            0 <= j < seq.len() && seq[j].key == k && (forall|i: int|
                0 <= i < j ==> #[trigger] seq[i].key != k) ==> line_find(seq, k) == Some(
                seq[j].val,
            ),
    decreases seq.len(),
{
    if seq.len() > 0 {
        let rest = seq.drop_first();
        lemma_line_find(rest, k);
        assert forall|j: int| 0 <= j < rest.len() implies #[trigger] rest[j] == seq[j + 1] by {}
        assert forall|j: int|
            #![trigger seq[j]]
            0 <= j < seq.len() && seq[j].key == k && (forall|i: int|
                0 <= i < j ==> #[trigger] seq[i].key != k) implies line_find(seq, k) == Some(
            seq[j].val,
        ) by {
            if j > 0 {
                assert(seq[0].key != k);
                assert(rest[j - 1] == seq[j]);
                assert forall|i: int| 0 <= i < j - 1 implies #[trigger] rest[i].key != k by {
                    assert(rest[i] == seq[i + 1]);
                }
            }
        }
        if forall|j: int| 0 <= j < seq.len() ==> #[trigger] seq[j].key != k {
            assert forall|j: int| 0 <= j < rest.len() implies #[trigger] rest[j].key != k by {
                assert(rest[j] == seq[j + 1]);
            }
        }
    }
}


/// A present key's value is the one at its unique position.
pub proof fn lemma_bget_present(s: Seq<u32>, l: int, j: int)
    requires
        bucket_wf(s),
        has(s, l, j),
    ensures
        bget(s, line(s, l)[j].key) == Some(line(s, l)[j].val),
{
    let k = line(s, l)[j].key;
    let seq = line(s, l);
    lemma_line_find(seq, k);
    assert forall|i: int| 0 <= i < j implies #[trigger] seq[i].key != k by {
        assert(has(s, l, i));
    }
    assert(line_find(seq, k) == Some(seq[j].val));
    let other = line(s, line1(k));
    if l != line1(k) {
        lemma_line_find(other, k);
        assert forall|i: int| 0 <= i < other.len() implies #[trigger] other[i].key != k by {
            assert(has(s, line1(k), i));
        }
        assert(line_find(other, k) is None);
    }
}

/// A key with no position has no value.
pub proof fn lemma_bget_absent(s: Seq<u32>, k: Key)
    requires
        bucket_wf(s),
        forall|l: int, j: int| #![trigger line(s, l)[j]] has(s, l, j) ==> line(s, l)[j].key != k,
    ensures
        bget(s, k) is None,
{
    let a = line(s, line1(k));
    let b = line(s, line2(k));
    lemma_line_find(a, k);
    lemma_line_find(b, k);
    assert(0 <= line1(k) < LINES) by {
        assert((spec_hash(k) >> 32u64) % LINES < LINES);
    }
    assert(0 <= line2(k) < LINES) by {
        assert(((spec_hash(k) >> 13u64) & 0x7FFFFu64) % LINES < LINES);
    }
    assert forall|i: int| 0 <= i < a.len() implies #[trigger] a[i].key != k by {
        assert(has(s, line1(k), i));
    }
    assert forall|i: int| 0 <= i < b.len() implies #[trigger] b[i].key != k by {
        assert(has(s, line2(k), i));
    }
}

/// `bget` is `None` exactly when the key has no position.
pub proof fn lemma_bget_none_absent(s: Seq<u32>, k: Key)
    requires
        bucket_wf(s),
        bget(s, k) is None,
    ensures
        forall|l: int, j: int| #![trigger line(s, l)[j]] has(s, l, j) ==> line(s, l)[j].key != k,
{
    assert forall|l: int, j: int| #![trigger line(s, l)[j]] has(s, l, j) implies line(s, l)[j].key != k by {
        if line(s, l)[j].key == k {
            lemma_bget_present(s, l, j);
        }
    }
}


/// A found value sits at some position with the key.
pub proof fn lemma_line_find_some(seq: Seq<Entry>, k: Key)
    requires
        line_find(seq, k) is Some,
    ensures
        exists|j: int|
            0 <= j < seq.len() && #[trigger] seq[j].key == k && seq[j].val == line_find(seq, k)->0,
    decreases seq.len(),
{
    if seq[0].key == k {
        assert(seq[0].key == k);
    } else {
        let rest = seq.drop_first();
        lemma_line_find_some(rest, k);
        let j = choose|j: int|
            0 <= j < rest.len() && #[trigger] rest[j].key == k && rest[j].val == line_find(rest, k)->0;
        assert(seq[j + 1] == rest[j]);
    }
}

/// A present key has a position holding its value.
pub proof fn lemma_bget_some_position(s: Seq<u32>, k: Key)
    requires
        bget(s, k) is Some,
    ensures
        exists|l: int, j: int|
            #![trigger line(s, l)[j]]
            has(s, l, j) && line(s, l)[j].key == k && line(s, l)[j].val == bget(s, k)->0,
{
    assert(0 <= line1(k) < LINES) by {
        assert((spec_hash(k) >> 32u64) % LINES < LINES);
    }
    assert(0 <= line2(k) < LINES) by {
        assert(((spec_hash(k) >> 13u64) & 0x7FFFFu64) % LINES < LINES);
    }
    if line_find(line(s, line1(k)), k) is Some {
        lemma_line_find_some(line(s, line1(k)), k);
        let j = choose|j: int|
            0 <= j < line(s, line1(k)).len() && #[trigger] line(s, line1(k))[j].key == k && line(
                s,
                line1(k),
            )[j].val == line_find(line(s, line1(k)), k)->0;
        assert(has(s, line1(k), j));
    } else {
        lemma_line_find_some(line(s, line2(k)), k);
        let j = choose|j: int|
            0 <= j < line(s, line2(k)).len() && #[trigger] line(s, line2(k))[j].key == k && line(
                s,
                line2(k),
            )[j].val == line_find(line(s, line2(k)), k)->0;
        assert(has(s, line2(k), j));
    }
}

/// Two well-formed buckets that hold the same entries for `k` (wherever they sit) agree on `k`.
pub proof fn lemma_bget_transfer(s0: Seq<u32>, s1: Seq<u32>, k: Key)
    requires
        bucket_wf(s0),
        bucket_wf(s1),
        forall|l: int, j: int|
            #![trigger line(s0, l)[j]]
            has(s0, l, j) && line(s0, l)[j].key == k ==> exists|l2: int, j2: int|
                #![trigger line(s1, l2)[j2]]
                has(s1, l2, j2) && line(s1, l2)[j2] == line(s0, l)[j],
        forall|l: int, j: int|
            #![trigger line(s1, l)[j]]
            has(s1, l, j) && line(s1, l)[j].key == k ==> exists|l2: int, j2: int|
                #![trigger line(s0, l2)[j2]]
                has(s0, l2, j2) && line(s0, l2)[j2] == line(s1, l)[j],
    ensures
        bget(s1, k) == bget(s0, k),
{
    if bget(s0, k) is Some {
        lemma_bget_some_position(s0, k);
        let (l, j) = choose|l: int, j: int|
            #![trigger line(s0, l)[j]]
            has(s0, l, j) && line(s0, l)[j].key == k && line(s0, l)[j].val == bget(s0, k)->0;
        let (l2, j2) = choose|l2: int, j2: int|
            #![trigger line(s1, l2)[j2]]
            has(s1, l2, j2) && line(s1, l2)[j2] == line(s0, l)[j];
        lemma_bget_present(s1, l2, j2);
    } else if bget(s1, k) is Some {
        lemma_bget_some_position(s1, k);
        let (l, j) = choose|l: int, j: int|
            #![trigger line(s1, l)[j]]
            has(s1, l, j) && line(s1, l)[j].key == k && line(s1, l)[j].val == bget(s1, k)->0;
        let (l2, j2) = choose|l2: int, j2: int|
            #![trigger line(s0, l2)[j2]]
            has(s0, l2, j2) && line(s0, l2)[j2] == line(s1, l)[j];
        lemma_bget_present(s0, l2, j2);
    }
}

} // verus!
