//! A partition: an ordered list of rows spread over the row segments it owns.
//!
//! A partition's record lives at word `ro` of a record block `rb` (several partitions share one
//! record block): `[n, live, nb, blk[0], .., blk[maxb - 1]]`. Row `s` of the partition is row `s % R`
//! of segment `blk[s / R]`, so segments fill in order; at most one trailing segment is empty.
//! [`prows`] is the partition's abstract row list and `live` always equals the number of rows not
//! marked dead.

use crate::blocks::{BLOCK_WORDS, Blocks};
#[cfg(verus_keep_ghost)]
use crate::bucket::bw;
use crate::bucket::{BlockIo, Key};
use crate::mem::Mem;
use crate::rows::{Geom, Segment};
#[cfg(verus_keep_ghost)]
use crate::rows::{Row, geom_wf, row};
use vstd::prelude::*;

verus! {

/// A partition's shape: its segment geometry and the most segments it may own.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PGeom {
    /// Geometry of each row segment.
    pub seg: Geom,
    /// Most segments the partition may own.
    pub maxb: u64,
}

/// Where a partition's record sits: record block `rb`, starting at word `ro`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PRef {
    /// Record block holding the record.
    pub rb: u32,
    /// First word of the record within `rb`.
    pub ro: u64,
}

/// The partition shape is valid: its segment shape is, and a record fits one block.
pub open spec fn pgeom_wf(pg: PGeom) -> bool {
    &&& geom_wf(pg.seg)
    &&& 1 <= pg.maxb
    &&& 3 + pg.maxb <= BLOCK_WORDS
}

/// The record at `pr` fits inside its record block.
pub open spec fn pref_wf(pr: PRef, pg: PGeom) -> bool {
    pr.ro + 3 + pg.maxb <= BLOCK_WORDS
}

/// Rows in the partition, dead ones included (record word 0).
pub open spec fn pn(w: Seq<u32>, pr: PRef) -> int {
    bw(w, pr.rb)[pr.ro as int] as int
}

/// Live-row count stored in the record (word 1).
pub open spec fn plive(w: Seq<u32>, pr: PRef) -> int {
    bw(w, pr.rb)[pr.ro + 1] as int
}

/// Segments the partition owns (record word 2).
pub open spec fn pnb(w: Seq<u32>, pr: PRef) -> int {
    bw(w, pr.rb)[pr.ro + 2] as int
}

/// Segment block `i` of the partition (record word `3 + i`).
pub open spec fn pblk(w: Seq<u32>, pr: PRef, i: int) -> u32 {
    bw(w, pr.rb)[pr.ro + 3 + i]
}

/// Partition row `s`: row `s % R` of segment `s / R`.
pub open spec fn prow(w: Seq<u32>, pr: PRef, pg: PGeom, s: int) -> Row {
    row(bw(w, pblk(w, pr, s / pg.seg.rows as int)), pg.seg, s % pg.seg.rows as int)
}

/// The partition's rows, in order.
pub open spec fn prows(w: Seq<u32>, pr: PRef, pg: PGeom) -> Seq<Row> {
    Seq::new(pn(w, pr) as nat, |s: int| prow(w, pr, pg, s))
}

/// Rows not marked dead.
pub open spec fn live_count(rows: Seq<Row>) -> int
    decreases rows.len(),
{
    if rows.len() == 0 {
        0
    } else {
        live_count(rows.drop_last()) + if rows.last().dead {
            0int
        } else {
            1int
        }
    }
}

/// The partition's invariant: valid shape, owned record and segment blocks, and a row count that
/// fills every segment but the last.
pub open spec fn part_wf(blocks: &Blocks, w: Seq<u32>, pr: PRef, pg: PGeom) -> bool {
    let r = pg.seg.rows as int;
    &&& pgeom_wf(pg)
    &&& pref_wf(pr, pg)
    &&& blocks.wf(w)
    &&& blocks.owned(pr.rb)
    &&& pnb(w, pr) <= pg.maxb
    &&& pn(w, pr) <= pnb(w, pr) * r
    &&& (pnb(w, pr) == 0 || (pnb(w, pr) - 1) * r <= pn(w, pr))
    &&& forall|i: int|
        #![trigger pblk(w, pr, i)]
        0 <= i < pnb(w, pr) ==> blocks.owned(pblk(w, pr, i)) && pblk(w, pr, i) != pr.rb
    &&& forall|i: int, j: int|
        #![trigger pblk(w, pr, i), pblk(w, pr, j)]
        0 <= i < j < pnb(w, pr) ==> pblk(w, pr, i) != pblk(w, pr, j)
    &&& plive(w, pr) == live_count(prows(w, pr, pg))
}

/// Block `c` holds the partition's record or one of its segments.
pub open spec fn in_part(w: Seq<u32>, pr: PRef, c: u32) -> bool {
    c == pr.rb || exists|i: int| 0 <= i < pnb(w, pr) && #[trigger] pblk(w, pr, i) == c
}

/// What a partition operation leaves alone: blocks outside the partition, and the record block's
/// words outside this record.
pub open spec fn part_frame(blocks: &Blocks, before: Seq<u32>, after: Seq<u32>, pr: PRef, pg: PGeom) -> bool {
    &&& blocks.wf(after)
    &&& forall|c: u32|
        #![trigger bw(after, c)]
        blocks.owned(c) && !in_part(before, pr, c) ==> bw(after, c) == bw(before, c)
    &&& forall|x: int|
        0 <= x < BLOCK_WORDS && !(pr.ro <= x < pr.ro + 3 + pg.maxb) ==> #[trigger] bw(after, pr.rb)[x]
            == bw(before, pr.rb)[x]
}

/// Row `s` lives in segment `s / R`, at row `s % R`, and that segment exists.
pub proof fn lemma_slot(s: int, r: int, n: int, nb: int)
    requires
        0 <= s < n,
        n <= nb * r,
        1 <= r,
    ensures
        0 <= s / r < nb,
        0 <= s % r < r,
        s == (s / r) * r + s % r,
{
    vstd::arithmetic::div_mod::lemma_fundamental_div_mod(s, r);
    vstd::arithmetic::div_mod::lemma_mod_bound(s, r);
    vstd::arithmetic::div_mod::lemma_div_pos_is_pos(s, r);
    assert((s / r) * r == r * (s / r)) by (nonlinear_arith);
    assert(s / r < nb) by (nonlinear_arith)
        requires
            (s / r) * r <= s,
            s < nb * r,
            1 <= r,
    ;
}

/// Marking row `s` dead lowers the live count by one when it was live.
pub proof fn lemma_live_kill(rows: Seq<Row>, s: int)
    requires
        0 <= s < rows.len(),
    ensures
        live_count(rows.update(s, Row { dead: true, ..rows[s] })) == live_count(rows) - if rows[s].dead {
            0int
        } else {
            1int
        },
    decreases rows.len(),
{
    let upd = rows.update(s, Row { dead: true, ..rows[s] });
    if s == rows.len() - 1 {
        assert(upd.drop_last() =~= rows.drop_last());
    } else {
        lemma_live_kill(rows.drop_last(), s);
        assert(upd.drop_last() =~= rows.drop_last().update(s, Row { dead: true, ..rows[s] }));
        assert(upd.last() == rows.last());
    }
}

/// Appending a live row raises the live count by one.
pub proof fn lemma_live_push(rows: Seq<Row>, x: Row)
    requires
        !x.dead,
    ensures
        live_count(rows.push(x)) == live_count(rows) + 1,
{
    assert(rows.push(x).drop_last() =~= rows);
}

/// The live count never exceeds the row count.
pub proof fn lemma_live_count_bounds(rows: Seq<Row>)
    ensures
        0 <= live_count(rows) <= rows.len(),
    decreases rows.len(),
{
    if rows.len() > 0 {
        lemma_live_count_bounds(rows.drop_last());
    }
}

/// A live row means the live count is positive.
pub proof fn lemma_live_pos(rows: Seq<Row>, s: int)
    requires
        0 <= s < rows.len(),
        !rows[s].dead,
    ensures
        live_count(rows) >= 1,
{
    lemma_live_kill(rows, s);
    lemma_live_count_bounds(rows.update(s, Row { dead: true, ..rows[s] }));
}

/// Facts that carry a partition from `(b0, w0)` to `(b1, w1)` unchanged for everyone else.
pub open spec fn part_kept(b0: Blocks, w0: Seq<u32>, b1: Blocks, w1: Seq<u32>, pr: PRef, pg: PGeom) -> bool {
    &&& forall|c: u32|
        #![trigger in_part(w0, pr, c)]
        b0.owned(c) && !in_part(w0, pr, c) ==> b1.owned(c) && !in_part(w1, pr, c) && bw(w1, c) == bw(w0, c)
    &&& forall|x: int|
        0 <= x < BLOCK_WORDS && !(pr.ro <= x < pr.ro + 3 + pg.maxb) ==> #[trigger] bw(w1, pr.rb)[x] == bw(w0, pr.rb)[x]
}

/// [`part_kept`] is reflexive.
pub proof fn lemma_part_kept_refl(b0: Blocks, w0: Seq<u32>, pr: PRef, pg: PGeom)
    ensures
        part_kept(b0, w0, b0, w0, pr, pg),
{
}

/// [`part_kept`] is transitive.
pub proof fn lemma_part_kept_trans(
    b0: Blocks,
    w0: Seq<u32>,
    b1: Blocks,
    w1: Seq<u32>,
    b2: Blocks,
    w2: Seq<u32>,
    pr: PRef,
    pg: PGeom,
)
    requires
        part_kept(b0, w0, b1, w1, pr, pg),
        part_kept(b1, w1, b2, w2, pr, pg),
    ensures
        part_kept(b0, w0, b2, w2, pr, pg),
{
    assert forall|c: u32|
        #![trigger in_part(w0, pr, c)]
        b0.owned(c) && !in_part(w0, pr, c) implies b2.owned(c) && !in_part(w2, pr, c) && bw(w2, c) == bw(w0, c) by {
        assert(b1.owned(c) && !in_part(w1, pr, c) && bw(w1, c) == bw(w0, c));
    }
    assert forall|x: int|
        0 <= x < BLOCK_WORDS && !(pr.ro <= x < pr.ro + 3 + pg.maxb) implies #[trigger] bw(w2, pr.rb)[x] == bw(w0, pr.rb)[x] by {
        assert(bw(w1, pr.rb)[x] == bw(w0, pr.rb)[x]);
    }
}

/// Block `c` is one of the partition's segments.
pub open spec fn in_seg(w: Seq<u32>, pr: PRef, c: u32) -> bool {
    exists|i: int| 0 <= i < pnb(w, pr) && #[trigger] pblk(w, pr, i) == c
}

/// Every segment of `w` was a segment in `w0`, or was not owned at all in `w0` (freshly allocated).
pub open spec fn seg_fresh(b0: Blocks, w0: Seq<u32>, w: Seq<u32>, pr: PRef) -> bool {
    forall|c: u32| #[trigger] in_seg(w, pr, c) ==> in_seg(w0, pr, c) || !b0.owned(c)
}

/// A partition whose record words and segments are unchanged, and still owned, is the same
/// partition. Other records in its record block may change.
pub proof fn lemma_part_transfer(b0: Blocks, w0: Seq<u32>, b1: Blocks, w1: Seq<u32>, pr: PRef, pg: PGeom)
    requires
        part_wf(&b0, w0, pr, pg),
        b1.wf(w1),
        b1.owned(pr.rb),
        forall|x: int| pr.ro <= x < pr.ro + 3 + pg.maxb ==> #[trigger] bw(w1, pr.rb)[x] == bw(w0, pr.rb)[x],
        forall|c: u32| #![trigger in_seg(w0, pr, c)] in_seg(w0, pr, c) ==> b1.owned(c) && bw(w1, c) == bw(w0, c),
    ensures
        part_wf(&b1, w1, pr, pg),
        prows(w1, pr, pg) == prows(w0, pr, pg),
        pnb(w1, pr) == pnb(w0, pr),
        forall|i: int| 0 <= i < pg.maxb ==> #[trigger] pblk(w1, pr, i) == pblk(w0, pr, i),
        forall|c: u32| #[trigger] in_part(w1, pr, c) == in_part(w0, pr, c),
        forall|c: u32| #[trigger] in_seg(w1, pr, c) == in_seg(w0, pr, c),
{
    assert(bw(w1, pr.rb)[pr.ro as int] == bw(w0, pr.rb)[pr.ro as int]);
    assert(bw(w1, pr.rb)[pr.ro + 1] == bw(w0, pr.rb)[pr.ro + 1]);
    assert(bw(w1, pr.rb)[pr.ro + 2] == bw(w0, pr.rb)[pr.ro + 2]);
    assert forall|i: int| 0 <= i < pg.maxb implies #[trigger] pblk(w1, pr, i) == pblk(w0, pr, i) by {
        assert(bw(w1, pr.rb)[pr.ro + 3 + i] == bw(w0, pr.rb)[pr.ro + 3 + i]);
    }
    assert forall|i: int| #![trigger pblk(w1, pr, i)] 0 <= i < pnb(w1, pr) implies b1.owned(pblk(w1, pr, i)) && pblk(w1, pr, i) != pr.rb by {
        assert(pblk(w0, pr, i) == pblk(w1, pr, i));
        assert(in_seg(w0, pr, pblk(w0, pr, i)));
    }
    assert forall|i: int, j: int| #![trigger pblk(w1, pr, i), pblk(w1, pr, j)] 0 <= i < j < pnb(w1, pr) implies pblk(w1, pr, i) != pblk(w1, pr, j) by {
        assert(pblk(w0, pr, i) == pblk(w1, pr, i) && pblk(w0, pr, j) == pblk(w1, pr, j));
    }
    assert forall|t: int| 0 <= t < pn(w0, pr) implies #[trigger] prows(w1, pr, pg)[t] == prows(w0, pr, pg)[t] by {
        lemma_slot(t, pg.seg.rows as int, pn(w0, pr), pnb(w0, pr));
        let q = t / pg.seg.rows as int;
        assert(pblk(w1, pr, q) == pblk(w0, pr, q));
        assert(in_seg(w0, pr, pblk(w0, pr, q)));
    }
    assert(prows(w1, pr, pg) =~= prows(w0, pr, pg));
    assert forall|c: u32| #[trigger] in_seg(w1, pr, c) == in_seg(w0, pr, c) by {
        if in_seg(w0, pr, c) {
            let i = choose|i: int| 0 <= i < pnb(w0, pr) && #[trigger] pblk(w0, pr, i) == c;
            assert(pblk(w1, pr, i) == c);
        }
        if in_seg(w1, pr, c) {
            let i = choose|i: int| 0 <= i < pnb(w1, pr) && #[trigger] pblk(w1, pr, i) == c;
            assert(pblk(w0, pr, i) == c);
        }
    }
    assert forall|c: u32| #[trigger] in_part(w1, pr, c) == in_part(w0, pr, c) by {
        assert(in_seg(w1, pr, c) == in_seg(w0, pr, c));
        if in_part(w0, pr, c) && c != pr.rb {
            let i = choose|i: int| 0 <= i < pnb(w0, pr) && #[trigger] pblk(w0, pr, i) == c;
            assert(in_seg(w0, pr, c));
        }
        if in_part(w1, pr, c) && c != pr.rb {
            let i = choose|i: int| 0 <= i < pnb(w1, pr) && #[trigger] pblk(w1, pr, i) == c;
            assert(in_seg(w1, pr, c));
        }
    }
}

/// A partition holds at most `maxb * R` rows, which fits a `u32` with room to spare.
pub proof fn lemma_part_len_bound(b: Blocks, w: Seq<u32>, pr: PRef, pg: PGeom)
    requires
        part_wf(&b, w, pr, pg),
    ensures
        prows(w, pr, pg).len() <= pg.maxb * pg.seg.rows,
        prows(w, pr, pg).len() < 0x1000_0000,
{
    assert(pnb(w, pr) * pg.seg.rows <= pg.maxb * pg.seg.rows) by (nonlinear_arith)
        requires
            pnb(w, pr) <= pg.maxb,
    ;
    assert(pg.maxb * pg.seg.rows <= 16384 * 4096) by (nonlinear_arith)
        requires
            pg.maxb <= 16384,
            pg.seg.rows <= 4096,
    ;
}

/// No live rows means every row is dead.
pub proof fn lemma_live_zero(rows: Seq<Row>)
    requires
        live_count(rows) == 0,
    ensures
        forall|s: int| 0 <= s < rows.len() ==> #[trigger] rows[s].dead,
    decreases rows.len(),
{
    if rows.len() > 0 {
        lemma_live_count_bounds(rows.drop_last());
        assert(live_count(rows.drop_last()) == 0);
        assert(rows.last().dead);
        lemma_live_zero(rows.drop_last());
        assert forall|s: int| 0 <= s < rows.len() implies #[trigger] rows[s].dead by {
            if s < rows.len() - 1 {
                assert(rows.drop_last()[s] == rows[s]);
            }
        }
    }
}

/// Operations on one partition's record and rows, proved against [`prows`].
pub struct Partition;

impl Partition {
    /// Writes an empty record at `pr`: no rows, no segments.
    #[expect(unused_variables, reason = "`pg` shapes the contract only.")]
    pub fn init<M: Mem>(blocks: &Blocks, m: &mut M, pr: PRef, pg: PGeom)
        requires
            blocks.wf(old(m).words()),
            blocks.owned(pr.rb),
            pgeom_wf(pg),
            pref_wf(pr, pg),
        ensures
            part_wf(blocks, final(m).words(), pr, pg),
            prows(final(m).words(), pr, pg).len() == 0,
            pnb(final(m).words(), pr) == 0,
            forall|c: u32|
                #![trigger bw(final(m).words(), c)]
                c != pr.rb && blocks.owned(c) ==> bw(final(m).words(), c) == bw(old(m).words(), c),
            forall|x: int|
                0 <= x < BLOCK_WORDS && !(pr.ro <= x < pr.ro + 3 + pg.maxb) ==> #[trigger] bw(final(m).words(), pr.rb)[x]
                    == bw(old(m).words(), pr.rb)[x],
    {
        BlockIo::write(blocks, m, pr.rb, pr.ro, 0);
        BlockIo::write(blocks, m, pr.rb, pr.ro + 1, 0);
        BlockIo::write(blocks, m, pr.rb, pr.ro + 2, 0);
        proof {
            assert(prows(m.words(), pr, pg) =~= Seq::<Row>::empty());
        }
    }

    /// Rows in the partition, dead ones included.
    #[expect(unused_variables, reason = "`pg` shapes the contract only.")]
    pub fn len<M: Mem>(blocks: &Blocks, m: &M, pr: PRef, pg: PGeom) -> (r: u64)
        requires
            part_wf(blocks, m.words(), pr, pg),
        ensures
            r == prows(m.words(), pr, pg).len(),
    {
        u64::from(BlockIo::read(blocks, m, pr.rb, pr.ro))
    }

    /// Rows in the partition not marked dead.
    #[expect(unused_variables, reason = "`pg` shapes the contract only.")]
    pub fn live<M: Mem>(blocks: &Blocks, m: &M, pr: PRef, pg: PGeom) -> (r: u64)
        requires
            part_wf(blocks, m.words(), pr, pg),
        ensures
            r == live_count(prows(m.words(), pr, pg)),
    {
        u64::from(BlockIo::read(blocks, m, pr.rb, pr.ro + 1))
    }

    /// The segment and in-segment row of partition row `s`: the block and row that
    /// [`Segment`]'s reads take, for reading one row in several parts.
    pub fn locate<M: Mem>(blocks: &Blocks, m: &M, pr: PRef, pg: PGeom, s: u64) -> (r: (u32, u64))
        requires
            part_wf(blocks, m.words(), pr, pg),
            s < prows(m.words(), pr, pg).len(),
        ensures
            r.0 == pblk(m.words(), pr, s as int / pg.seg.rows as int),
            r.1 == s % pg.seg.rows,
            blocks.owned(r.0),
            r.0 != pr.rb,
            r.1 < pg.seg.rows,
            0 <= (s as int / pg.seg.rows as int) < pnb(m.words(), pr),
    {
        proof {
            lemma_slot(s as int, pg.seg.rows as int, pn(m.words(), pr), pnb(m.words(), pr));
        }
        let q = s / pg.seg.rows;
        let b = BlockIo::read(blocks, m, pr.rb, pr.ro + 3 + q);
        proof {
            assert(pblk(m.words(), pr, q as int) == b);
        }
        (b, s % pg.seg.rows)
    }

    /// Key of partition row `s`.
    pub fn key<M: Mem>(blocks: &Blocks, m: &M, pr: PRef, pg: PGeom, s: u64) -> (r: Key)
        requires
            part_wf(blocks, m.words(), pr, pg),
            s < prows(m.words(), pr, pg).len(),
        ensures
            r == prows(m.words(), pr, pg)[s as int].key,
    {
        let (b, i) = Self::locate(blocks, m, pr, pg, s);
        Segment::key(blocks, m, b, pg.seg, i)
    }

    /// Whether partition row `s` is marked dead.
    pub fn is_dead<M: Mem>(blocks: &Blocks, m: &M, pr: PRef, pg: PGeom, s: u64) -> (r: bool)
        requires
            part_wf(blocks, m.words(), pr, pg),
            s < prows(m.words(), pr, pg).len(),
        ensures
            r == prows(m.words(), pr, pg)[s as int].dead,
    {
        let (b, i) = Self::locate(blocks, m, pr, pg, s);
        Segment::is_dead(blocks, m, b, pg.seg, i)
    }

    /// Copies the payload of partition row `s` into `dst`, which holds `pg.seg.pw` words.
    pub fn payload_into<M: Mem>(blocks: &Blocks, m: &M, pr: PRef, pg: PGeom, s: u64, dst: &mut [u32])
        requires
            part_wf(blocks, m.words(), pr, pg),
            s < prows(m.words(), pr, pg).len(),
            old(dst)@.len() == pg.seg.pw,
        ensures
            final(dst)@ == prows(m.words(), pr, pg)[s as int].payload,
            final(dst)@.len() == old(dst)@.len(),
    {
        let (b, i) = Self::locate(blocks, m, pr, pg, s);
        Segment::payload_into(blocks, m, b, pg.seg, i, dst);
    }

    /// Marks row `s` dead, keeping the live count exact.
    #[verifier::spinoff_prover]
    #[verifier::rlimit(60)]
    pub fn kill<M: Mem>(blocks: &Blocks, m: &mut M, pr: PRef, pg: PGeom, s: u64)
        requires
            part_wf(blocks, old(m).words(), pr, pg),
            s < prows(old(m).words(), pr, pg).len(),
        ensures
            part_wf(blocks, final(m).words(), pr, pg),
            part_frame(blocks, old(m).words(), final(m).words(), pr, pg),
            pnb(final(m).words(), pr) == pnb(old(m).words(), pr),
            forall|q: int|
                0 <= q < pg.maxb ==> #[trigger] pblk(final(m).words(), pr, q) == pblk(old(m).words(), pr, q),
            prows(final(m).words(), pr, pg) == prows(old(m).words(), pr, pg).update(
                s as int,
                Row { dead: true, ..prows(old(m).words(), pr, pg)[s as int] },
            ),
    {
        let ghost w0 = m.words();
        let ghost rows0 = prows(w0, pr, pg);
        let (b, i) = Self::locate(blocks, m, pr, pg, s);
        let was = Segment::is_dead(blocks, m, b, pg.seg, i);
        Segment::kill(blocks, m, b, pg.seg, i);
        let ghost w1 = m.words();
        if !was {
            let lv = BlockIo::read(blocks, m, pr.rb, pr.ro + 1);
            proof {
                assert(bw(w1, pr.rb) == bw(w0, pr.rb));
                lemma_live_count_bounds(rows0);
                assert(lv as int == live_count(rows0));
                lemma_live_pos(rows0, s as int);
            }
            BlockIo::write(blocks, m, pr.rb, pr.ro + 1, lv - 1);
        }
        proof {
            let w2 = m.words();
            let r = pg.seg.rows as int;
            let q = s as int / r;
            assert(bw(w1, pr.rb) == bw(w0, pr.rb));
            assert(pn(w2, pr) == pn(w0, pr));
            assert(pnb(w2, pr) == pnb(w0, pr));
            assert forall|x: int| 0 <= x < pg.maxb implies #[trigger] pblk(w2, pr, x) == pblk(w0, pr, x) by {}
            let rows2 = prows(w2, pr, pg);
            let expect = rows0.update(s as int, Row { dead: true, ..rows0[s as int] });
            assert forall|t: int| 0 <= t < rows2.len() implies #[trigger] rows2[t] == expect[t] by {
                lemma_slot(t, r, pn(w0, pr), pnb(w0, pr));
                let qt = t / r;
                let bt = pblk(w0, pr, qt);
                assert(blocks.owned(bt) && bt != pr.rb);
                if qt != q {
                    assert(bt != b);
                    assert(bw(w2, bt) == bw(w1, bt));
                    assert(bw(w1, bt) == bw(w0, bt));
                } else {
                    assert(bw(w2, b) == bw(w1, b));
                    if t != s {
                        assert(t % r != s as int % r) by {
                            lemma_slot(s as int, r, pn(w0, pr), pnb(w0, pr));
                        }
                    }
                }
            }
            assert(rows2 =~= expect);
            lemma_live_kill(rows0, s as int);
            assert forall|c: u32|
                #![trigger bw(w2, c)]
                blocks.owned(c) && !in_part(w0, pr, c) implies bw(w2, c) == bw(w0, c) by {
                assert(c != b) by {
                    assert(pblk(w0, pr, q) == b);
                }
                assert(c != pr.rb);
            }
            assert forall|i2: int|
                #![trigger pblk(w2, pr, i2)]
                0 <= i2 < pnb(w2, pr) implies blocks.owned(pblk(w2, pr, i2)) && pblk(w2, pr, i2) != pr.rb by {
                assert(pblk(w0, pr, i2) == pblk(w2, pr, i2));
            }
        }
    }

    /// Appends a live row; grows the partition by one segment when the last one is full. `None`
    /// (nothing changed) when the partition already owns `maxb` segments or memory cannot grow.
    #[verifier::spinoff_prover]
    #[verifier::rlimit(200)]
    pub fn append<M: Mem>(blocks: &mut Blocks, m: &mut M, pr: PRef, pg: PGeom, key: Key, payload: &[u32]) -> (r: Option<u64>)
        requires
            part_wf(&*old(blocks), old(m).words(), pr, pg),
            payload@.len() == pg.seg.pw,
        ensures
            part_wf(&*final(blocks), final(m).words(), pr, pg),
            seg_fresh(*old(blocks), old(m).words(), final(m).words(), pr),
            forall|c: u32| old(blocks).owned(c) ==> #[trigger] final(blocks).owned(c),
            r is Some ==> r->0 == prows(old(m).words(), pr, pg).len() && prows(final(m).words(), pr, pg)
                == prows(old(m).words(), pr, pg).push(Row { key, dead: false, payload: payload@ }),
            r is None ==> prows(final(m).words(), pr, pg) == prows(old(m).words(), pr, pg),
            part_kept(*old(blocks), old(m).words(), *final(blocks), final(m).words(), pr, pg),
    {
        let ghost w0 = m.words();
        let ghost b0 = *blocks;
        let ghost rows0 = prows(w0, pr, pg);
        let n = u64::from(BlockIo::read(blocks, m, pr.rb, pr.ro));
        let nb = u64::from(BlockIo::read(blocks, m, pr.rb, pr.ro + 2));
        let r = pg.seg.rows;
        proof {
            assert(nb * r <= pg.maxb * r) by (nonlinear_arith)
                requires
                    nb <= pg.maxb,
            ;
            assert(pg.maxb * r <= 16384 * 4096) by (nonlinear_arith)
                requires
                    pg.maxb <= 16384,
                    r <= 4096,
            ;
        }
        if n == nb * r {
            if nb >= pg.maxb {
                proof {
                    lemma_part_kept_refl(b0, w0, pr, pg);
                }
                return None;
            }
            let fresh = if let Some(b) = blocks.alloc(m) { b } else {
                proof {
                    Self::lemma_alloc_keeps_part(b0, *blocks, w0, m.words(), pr, pg);
                    let wf = m.words();
                    assert(bw(wf, pr.rb) == bw(w0, pr.rb));
                    assert forall|c: u32| #[trigger] in_seg(wf, pr, c) implies in_seg(w0, pr, c) || !b0.owned(c) by {
                        let i = choose|i: int| 0 <= i < pnb(wf, pr) && #[trigger] pblk(wf, pr, i) == c;
                        assert(pblk(w0, pr, i) == c);
                    }
                }
                return None;
            };
            proof {
                Self::lemma_alloc_keeps_part(b0, *blocks, w0, m.words(), pr, pg);
            }
            let ghost wa = m.words();
            proof {
                assert(bw(wa, pr.rb) == bw(w0, pr.rb));
                assert forall|i: int| 0 <= i < pnb(w0, pr) implies #[trigger] pblk(wa, pr, i) == pblk(w0, pr, i) by {}
            }
            BlockIo::write(blocks, m, pr.rb, pr.ro + 3 + nb, fresh);
            BlockIo::write(blocks, m, pr.rb, pr.ro + 2, (nb + 1) as u32);
            proof {
                Self::lemma_grew(b0, *blocks, w0, wa, m.words(), pr, pg, fresh);
            }
        }
        let ghost w1 = m.words();
        let ghost b1 = *blocks;
        proof {
            if n != nb * r {
                lemma_part_kept_refl(b0, w0, pr, pg);
            }
            assert(seg_fresh(b0, w0, w1, pr));
            assert(part_kept(b0, w0, b1, w1, pr, pg));
            assert(part_wf(&b1, w1, pr, pg));
            assert(prows(w1, pr, pg) == rows0);
            assert(n < pnb(w1, pr) * r) by (nonlinear_arith)
                requires
                    n <= nb * r,
                    n == nb * r ==> pnb(w1, pr) == nb + 1,
                    n < nb * r ==> pnb(w1, pr) == nb,
                    r >= 1,
            ;
        }
        let q = n / r;
        let i = n % r;
        proof {
            lemma_slot(n as int, r as int, n as int + 1, pnb(w1, pr));
        }
        let b = BlockIo::read(blocks, m, pr.rb, pr.ro + 3 + q);
        proof {
            assert(pblk(w1, pr, q as int) == b);
        }
        Segment::put(blocks, m, b, pg.seg, i, key, payload);
        let ghost w2 = m.words();
        proof {
            assert(bw(w2, pr.rb) == bw(w1, pr.rb));
            lemma_live_count_bounds(rows0);
        }
        let lv = BlockIo::read(blocks, m, pr.rb, pr.ro + 1);
        BlockIo::write(blocks, m, pr.rb, pr.ro, (n + 1) as u32);
        BlockIo::write(blocks, m, pr.rb, pr.ro + 1, lv + 1);
        proof {
            Self::lemma_appended(b1, w1, w2, m.words(), pr, pg, b, key, payload@);
            lemma_live_push(rows0, Row { key, dead: false, payload: payload@ });
            lemma_part_kept_trans(b0, w0, b1, w1, b1, m.words(), pr, pg);
            assert(seg_fresh(b0, w0, m.words(), pr));
        }
        Some(n)
    }

    /// The allocator's frame keeps a partition and its rows.
    proof fn lemma_alloc_keeps_part(b0: Blocks, b1: Blocks, w0: Seq<u32>, w1: Seq<u32>, pr: PRef, pg: PGeom)
        requires
            part_wf(&b0, w0, pr, pg),
            b1.wf(w1),
            b0.unchanged_owned(w0, w1),
            b1.high_water >= b0.high_water,
            forall|c: u32| b0.owned(c) ==> #[trigger] b1.owned(c),
        ensures
            part_wf(&b1, w1, pr, pg),
            prows(w1, pr, pg) == prows(w0, pr, pg),
            forall|c: u32| #![trigger bw(w1, c)] b0.owned(c) ==> bw(w1, c) == bw(w0, c),
            part_kept(b0, w0, b1, w1, pr, pg),
            forall|c: u32| #[trigger] in_part(w1, pr, c) == in_part(w0, pr, c),
    {
        crate::subject_table::lemma_base_monotone_le(b0.high_water, b1.high_water);
        assert forall|c: u32| #![trigger bw(w1, c)] b0.owned(c) implies bw(w1, c) == bw(w0, c) by {
            crate::bucket::lemma_bw_unchanged(b0, w0, w1, c);
        }
        assert(bw(w1, pr.rb) == bw(w0, pr.rb));
        assert forall|i: int| #![trigger pblk(w1, pr, i)] 0 <= i < pnb(w1, pr) implies b1.owned(pblk(w1, pr, i)) && pblk(w1, pr, i) != pr.rb by {
            assert(pblk(w0, pr, i) == pblk(w1, pr, i));
        }
        assert forall|i: int, j: int| #![trigger pblk(w1, pr, i), pblk(w1, pr, j)] 0 <= i < j < pnb(w1, pr) implies pblk(w1, pr, i) != pblk(w1, pr, j) by {
            assert(pblk(w0, pr, i) == pblk(w1, pr, i) && pblk(w0, pr, j) == pblk(w1, pr, j));
        }
        assert forall|t: int| 0 <= t < pn(w0, pr) implies #[trigger] prows(w1, pr, pg)[t] == prows(w0, pr, pg)[t] by {
            lemma_slot(t, pg.seg.rows as int, pn(w0, pr), pnb(w0, pr));
            let q = t / pg.seg.rows as int;
            assert(b0.owned(pblk(w0, pr, q)));
        }
        assert(prows(w1, pr, pg) =~= prows(w0, pr, pg));
        assert forall|c: u32| #[trigger] in_part(w1, pr, c) == in_part(w0, pr, c) by {
            if in_part(w0, pr, c) && c != pr.rb {
                let i = choose|i: int| 0 <= i < pnb(w0, pr) && #[trigger] pblk(w0, pr, i) == c;
                assert(pblk(w1, pr, i) == c);
            }
            if in_part(w1, pr, c) && c != pr.rb {
                let i = choose|i: int| 0 <= i < pnb(w1, pr) && #[trigger] pblk(w1, pr, i) == c;
                assert(pblk(w0, pr, i) == c);
            }
        }
    }

    /// Recording a fresh segment at the end of the block list keeps the rows and the frame.
    #[verifier::spinoff_prover]
    #[verifier::rlimit(100)]
    proof fn lemma_grew(b0: Blocks, b1: Blocks, w0: Seq<u32>, wa: Seq<u32>, w: Seq<u32>, pr: PRef, pg: PGeom, fresh: u32)
        requires
            part_wf(&b0, w0, pr, pg),
            part_wf(&b1, wa, pr, pg),
            prows(wa, pr, pg) == prows(w0, pr, pg),
            part_kept(b0, w0, b1, wa, pr, pg),
            forall|c: u32| #[trigger] in_part(wa, pr, c) == in_part(w0, pr, c),
            pnb(wa, pr) < pg.maxb,
            pn(wa, pr) == pnb(wa, pr) * pg.seg.rows,
            b1.owned(fresh),
            !b0.owned(fresh),
            b1.wf(w),
            bw(w, pr.rb) == bw(wa, pr.rb).update(pr.ro + 3 + pnb(wa, pr), fresh).update(pr.ro + 2, (pnb(wa, pr) + 1) as u32),
            forall|c: u32| #![trigger bw(w, c)] c != pr.rb && b1.owned(c) ==> bw(w, c) == bw(wa, c),
            pnb(wa, pr) == pnb(w0, pr),
            forall|i: int| 0 <= i < pnb(w0, pr) ==> #[trigger] pblk(wa, pr, i) == pblk(w0, pr, i),
        ensures
            seg_fresh(b0, w0, w, pr),
            part_wf(&b1, w, pr, pg),
            prows(w, pr, pg) == prows(w0, pr, pg),
            pnb(w, pr) == pnb(wa, pr) + 1,
            part_kept(b0, w0, b1, w, pr, pg),
    {
        let nb = pnb(wa, pr);
        let r = pg.seg.rows as int;
        assert(pn(w, pr) == pn(wa, pr));
        assert(pnb(w, pr) == nb + 1);
        assert forall|i: int| 0 <= i < nb implies #[trigger] pblk(w, pr, i) == pblk(wa, pr, i) by {}
        assert(pblk(w, pr, nb) == fresh);
        assert(!in_part(wa, pr, fresh)) by {
            if in_part(wa, pr, fresh) {
                assert(in_part(w0, pr, fresh));
                assert(fresh != pr.rb);
                let i = choose|i: int| 0 <= i < pnb(w0, pr) && #[trigger] pblk(w0, pr, i) == fresh;
            }
        }
        assert forall|i: int| #![trigger pblk(w, pr, i)] 0 <= i < pnb(w, pr) implies b1.owned(pblk(w, pr, i)) && pblk(w, pr, i) != pr.rb by {
            if i < nb {
                assert(pblk(wa, pr, i) == pblk(w, pr, i));
            }
        }
        assert forall|i: int, j: int| #![trigger pblk(w, pr, i), pblk(w, pr, j)] 0 <= i < j < pnb(w, pr) implies pblk(w, pr, i) != pblk(w, pr, j) by {
            assert(pblk(wa, pr, i) == pblk(w, pr, i));
            if j == nb {
                assert(in_part(wa, pr, pblk(wa, pr, i)));
            } else {
                assert(pblk(wa, pr, j) == pblk(w, pr, j));
            }
        }
        assert(nb * r <= (nb + 1) * r) by (nonlinear_arith)
            requires
                r >= 1,
        ;
        assert forall|t: int| 0 <= t < pn(wa, pr) implies #[trigger] prows(w, pr, pg)[t] == prows(wa, pr, pg)[t] by {
            lemma_slot(t, r, pn(wa, pr), nb);
            let q = t / r;
            assert(pblk(w, pr, q) == pblk(wa, pr, q));
        }
        assert(prows(w, pr, pg) =~= prows(wa, pr, pg));
        assert(plive(w, pr) == plive(wa, pr));
        assert forall|c: u32|
            #![trigger bw(w, c)]
            b0.owned(c) && !in_part(w0, pr, c) implies b1.owned(c) && !in_part(w, pr, c) && bw(w, c) == bw(w0, c) by {
            assert(b1.owned(c) && !in_part(wa, pr, c) && bw(wa, c) == bw(w0, c));
            assert(c != pr.rb);
            assert(c != fresh);
            if in_part(w, pr, c) {
                let i = choose|i: int| 0 <= i < pnb(w, pr) && #[trigger] pblk(w, pr, i) == c;
                assert(i < nb);
                assert(pblk(wa, pr, i) == c);
            }
        }
        assert forall|c: u32| #[trigger] in_seg(w, pr, c) implies in_seg(w0, pr, c) || !b0.owned(c) by {
            let i = choose|i: int| 0 <= i < pnb(w, pr) && #[trigger] pblk(w, pr, i) == c;
            if i < nb {
                assert(pblk(wa, pr, i) == pblk(w, pr, i));
                assert(pblk(w0, pr, i) == c);
            }
        }
    }

    /// Writing the new row and bumping the counts appends exactly that row.
    proof fn lemma_appended(b1: Blocks, w1: Seq<u32>, w2: Seq<u32>, w: Seq<u32>, pr: PRef, pg: PGeom, b: u32, key: Key, payload: Seq<u32>)
        requires
            part_wf(&b1, w1, pr, pg),
            pn(w1, pr) < pnb(w1, pr) * pg.seg.rows,
            b == pblk(w1, pr, pn(w1, pr) / pg.seg.rows as int),
            0 <= (pn(w1, pr) / pg.seg.rows as int) < pnb(w1, pr),
            crate::rows::row_frame(&b1, w1, w2, b, pg.seg, pn(w1, pr) % pg.seg.rows as int),
            row(bw(w2, b), pg.seg, pn(w1, pr) % pg.seg.rows as int) == (Row { key, dead: false, payload }),
            b1.wf(w),
            plive(w1, pr) < u32::MAX,
            pn(w1, pr) < u32::MAX,
            bw(w, pr.rb) == bw(w2, pr.rb).update(pr.ro as int, (pn(w1, pr) + 1) as u32).update(pr.ro + 1, (plive(w1, pr) + 1) as u32),
            forall|c: u32| #![trigger bw(w, c)] c != pr.rb && b1.owned(c) ==> bw(w, c) == bw(w2, c),
        ensures
            part_wf(&b1, w, pr, pg),
            prows(w, pr, pg) == prows(w1, pr, pg).push(Row { key, dead: false, payload }),
            part_kept(b1, w1, b1, w, pr, pg),
            forall|c: u32| #[trigger] in_seg(w, pr, c) == in_seg(w1, pr, c),
    {
        let r = pg.seg.rows as int;
        let n = pn(w1, pr);
        let q = n / r;
        assert(b1.owned(b) && b != pr.rb);
        assert(bw(w2, pr.rb) == bw(w1, pr.rb));
        assert(pnb(w, pr) == pnb(w1, pr));
        assert forall|i: int| 0 <= i < pnb(w1, pr) implies #[trigger] pblk(w, pr, i) == pblk(w1, pr, i) by {}
        let expect = prows(w1, pr, pg).push(Row { key, dead: false, payload });
        assert forall|t: int| 0 <= t < n + 1 implies #[trigger] prows(w, pr, pg)[t] == expect[t] by {
            lemma_slot(t, r, n + 1, pnb(w1, pr));
            let qt = t / r;
            let bt = pblk(w1, pr, qt);
            assert(pblk(w, pr, qt) == bt);
            if qt != q {
                assert(bt != b);
                assert(bw(w, bt) == bw(w2, bt));
            } else if t != n {
                assert(t % r != n % r) by {
                    lemma_slot(n, r, n + 1, pnb(w1, pr));
                }
            }
        }
        assert(prows(w, pr, pg) =~= expect);
        lemma_live_push(prows(w1, pr, pg), Row { key, dead: false, payload });
        assert(n + 1 <= pnb(w, pr) * r);
        assert forall|i: int| #![trigger pblk(w, pr, i)] 0 <= i < pnb(w, pr) implies b1.owned(pblk(w, pr, i)) && pblk(w, pr, i) != pr.rb by {
            assert(pblk(w1, pr, i) == pblk(w, pr, i));
        }
        assert forall|i: int, j: int| #![trigger pblk(w, pr, i), pblk(w, pr, j)] 0 <= i < j < pnb(w, pr) implies pblk(w, pr, i) != pblk(w, pr, j) by {
            assert(pblk(w1, pr, i) == pblk(w, pr, i) && pblk(w1, pr, j) == pblk(w, pr, j));
        }
        assert forall|c: u32|
            #![trigger bw(w, c)]
            b1.owned(c) && !in_part(w1, pr, c) implies b1.owned(c) && !in_part(w, pr, c) && bw(w, c) == bw(w1, c) by {
            assert(c != pr.rb);
            assert(c != b) by {
                assert(pblk(w1, pr, q) == b);
            }
            if in_part(w, pr, c) {
                let i = choose|i: int| 0 <= i < pnb(w, pr) && #[trigger] pblk(w, pr, i) == c;
                assert(pblk(w1, pr, i) == c);
            }
        }
        assert forall|c: u32| #[trigger] in_seg(w, pr, c) == in_seg(w1, pr, c) by {
            if in_seg(w1, pr, c) {
                let i = choose|i: int| 0 <= i < pnb(w1, pr) && #[trigger] pblk(w1, pr, i) == c;
                assert(pblk(w, pr, i) == c);
            }
            if in_seg(w, pr, c) {
                let i = choose|i: int| 0 <= i < pnb(w, pr) && #[trigger] pblk(w, pr, i) == c;
                assert(pblk(w1, pr, i) == c);
            }
        }
    }
}

} // verus!

#[cfg(test)]
mod tests {
    use super::{PGeom, PRef, Partition};
    use crate::blocks::Blocks;
    use crate::bucket::{BlockIo, Key};
    use crate::mem::VecMem;
    use crate::rows::Geom;

    #[test]
    fn partition_matches_a_vec_across_segments() {
        let mut m = VecMem::new();
        let mut blocks = Blocks::format(&mut m).expect("format");
        let rb = blocks.alloc(&mut m).expect("record block");
        let pg = PGeom {
            seg: Geom { rows: 7, pw: 3 },
            maxb: 20,
        };
        // The record sits mid-block; its neighbours belong to other partitions.
        let pr = PRef { rb, ro: 100 };
        BlockIo::write(&blocks, &mut m, rb, 99, 0xABCD);
        BlockIo::write(&blocks, &mut m, rb, 123, 0x1234);
        Partition::init(&blocks, &mut m, pr, pg);

        let mut model: Vec<(Key, bool, Vec<u32>)> = Vec::new();
        for s in 0..140u32 {
            let key = Key {
                shard: s % 3,
                vertex: s,
                passage: 0,
            };
            let payload = vec![s, s ^ 0xFFFF, s.wrapping_mul(31)];
            assert_eq!(
                Partition::append(&mut blocks, &mut m, pr, pg, key, &payload),
                Some(u64::from(s))
            );
            model.push((key, false, payload));
            if s % 5 == 0 {
                let victim = u64::from(s / 2);
                Partition::kill(&blocks, &mut m, pr, pg, victim);
                model[victim as usize].1 = true;
            }
        }
        // maxb = 20 segments of 7 rows: the 141st append is refused and changes nothing.
        let none = Partition::append(
            &mut blocks,
            &mut m,
            pr,
            pg,
            Key {
                shard: 0,
                vertex: 0,
                passage: 0,
            },
            &[0, 0, 0],
        );
        assert_eq!(none, None);

        assert_eq!(Partition::len(&blocks, &m, pr, pg), 140);
        let live = model.iter().filter(|r| !r.1).count() as u64;
        assert_eq!(Partition::live(&blocks, &m, pr, pg), live);
        let mut buf = [0u32; 3];
        for (s, (key, dead, payload)) in model.iter().enumerate() {
            let s = s as u64;
            assert_eq!(Partition::key(&blocks, &m, pr, pg, s), *key);
            assert_eq!(Partition::is_dead(&blocks, &m, pr, pg, s), *dead);
            Partition::payload_into(&blocks, &m, pr, pg, s, &mut buf);
            assert_eq!(&buf[..], &payload[..]);
        }
        assert_eq!(BlockIo::read(&blocks, &m, rb, 99), 0xABCD);
        assert_eq!(BlockIo::read(&blocks, &m, rb, 123), 0x1234);
    }
}
