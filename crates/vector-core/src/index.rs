//! One vector index: its subject table, its partitions, and the correspondence between them.
//!
//! The index root block holds the partition count (word 0) and the record blocks (words `1..`); `K`
//! records share a record block, so partition `p`'s record is record `p % K` of record block
//! `p / K`. [`index_wf`] keeps every structure in blocks of its own and ties the subject table to the
//! rows: a key the table maps to `(p, s)` has a live row there carrying that key ([`table_to_rows`]),
//! and every live row is the one the table maps its key to ([`rows_to_table`]).

use crate::blocks::{BLOCK_WORDS, Blocks};
#[cfg(verus_keep_ghost)]
use crate::bucket::bw;
use crate::bucket::{BlockIo, DELETED, Key, Val};
use crate::mem::Mem;
use crate::partition::{PGeom, PRef, Partition};
#[cfg(verus_keep_ghost)]
use crate::partition::{in_seg, part_wf, pblk, pgeom_wf, pnb, pref_wf, prows};
use crate::subject_table::SubjectTable;
#[cfg(verus_keep_ghost)]
use crate::subject_table::{in_table, table_wf, tget};
use vstd::prelude::*;

verus! {

/// An index's fixed shape: its partitions' shape and how many records share a record block.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct IGeom {
    /// Shape of every partition of the index.
    pub pg: PGeom,
    /// Partition records per record block.
    pub k: u64,
    /// Centroid words stored after each partition's record.
    pub cw: u64,
}

/// Where an index lives: its subject table's directory and its root block.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Ix {
    /// Directory block of the subject table.
    pub d: u32,
    /// Root block: the partition count, then the record blocks.
    pub root: u32,
}

/// Words per record slot: the partition record, then the partition's centroid.
pub open spec fn rw(ig: IGeom) -> int {
    3 + ig.pg.maxb + ig.cw
}

/// The index shape is valid: its partition shape is, and `k` records fit one block.
pub open spec fn igeom_wf(ig: IGeom) -> bool {
    &&& pgeom_wf(ig.pg)
    &&& 1 <= ig.k
    &&& ig.k * rw(ig) <= BLOCK_WORDS
}

/// Partitions in the index (root word 0).
pub open spec fn npart(w: Seq<u32>, ix: Ix) -> int {
    bw(w, ix.root)[0] as int
}

/// Record block `j` (root word `1 + j`).
pub open spec fn recblk(w: Seq<u32>, ix: Ix, j: int) -> u32 {
    bw(w, ix.root)[1 + j]
}

/// Record blocks in use: one per `K` partitions.
pub open spec fn nrec(w: Seq<u32>, ix: Ix, ig: IGeom) -> int {
    (npart(w, ix) + ig.k - 1) / ig.k as int
}

/// Where partition `p`'s record sits: record `p % K` of record block `p / K`.
pub open spec fn pref(w: Seq<u32>, ix: Ix, ig: IGeom, p: int) -> PRef {
    PRef { rb: recblk(w, ix, p / ig.k as int), ro: ((p % ig.k as int) * rw(ig)) as u64 }
}

/// The subject table points only at live rows that carry the key.
#[verifier::opaque]
pub open spec fn table_to_rows(w: Seq<u32>, ix: Ix, ig: IGeom) -> bool {
    forall|k: Key|
        #![trigger tget(w, ix.d, k)]
        tget(w, ix.d, k) is Some && tget(w, ix.d, k)->0.part != DELETED ==> {
            let v = tget(w, ix.d, k)->0;
            &&& (v.part as int) < npart(w, ix)
            &&& (v.slot as int) < prows(w, pref(w, ix, ig, v.part as int), ig.pg).len()
            &&& prows(w, pref(w, ix, ig, v.part as int), ig.pg)[v.slot as int].key == k
            &&& !prows(w, pref(w, ix, ig, v.part as int), ig.pg)[v.slot as int].dead
        }
}

/// Every live row is where the subject table maps its key.
#[verifier::opaque]
pub open spec fn rows_to_table(w: Seq<u32>, ix: Ix, ig: IGeom) -> bool {
    forall|p: int, s: int|
        #![trigger prows(w, pref(w, ix, ig, p), ig.pg)[s]]
        0 <= p < npart(w, ix) && 0 <= s < prows(w, pref(w, ix, ig, p), ig.pg).len() && !prows(
            w,
            pref(w, ix, ig, p),
            ig.pg,
        )[s].dead ==> {
            let k = prows(w, pref(w, ix, ig, p), ig.pg)[s].key;
            &&& tget(w, ix.d, k) is Some
            &&& tget(w, ix.d, k)->0.part == p
            &&& tget(w, ix.d, k)->0.slot == s
        }
}

/// Every structure of the index sits in blocks of its own.
#[verifier::opaque]
pub open spec fn layout_ok(blocks: &Blocks, w: Seq<u32>, ix: Ix, ig: IGeom) -> bool {
    &&& blocks.owned(ix.root)
    &&& ix.root != ix.d
    &&& !in_table(w, ix.d, ix.root)
    &&& npart(w, ix) <= ig.k * (BLOCK_WORDS - 1)
    &&& forall|j: int|
        #![trigger recblk(w, ix, j)]
        0 <= j < nrec(w, ix, ig) ==> blocks.owned(recblk(w, ix, j)) && recblk(w, ix, j) != ix.root
            && !in_table(w, ix.d, recblk(w, ix, j))
    &&& forall|i: int, j: int|
        #![trigger recblk(w, ix, i), recblk(w, ix, j)]
        0 <= i < j < nrec(w, ix, ig) ==> recblk(w, ix, i) != recblk(w, ix, j)
    &&& forall|p: int|
        #![trigger pref(w, ix, ig, p)]
        0 <= p < npart(w, ix) ==> part_wf(blocks, w, pref(w, ix, ig, p), ig.pg)
    &&& forall|p: int, c: u32|
        #![trigger in_seg(w, pref(w, ix, ig, p), c)]
        0 <= p < npart(w, ix) && in_seg(w, pref(w, ix, ig, p), c) ==> !in_table(w, ix.d, c) && c
            != ix.root && forall|j: int| 0 <= j < nrec(w, ix, ig) ==> #[trigger] recblk(w, ix, j) != c
    &&& forall|p: int, q: int, c: u32|
        #![trigger in_seg(w, pref(w, ix, ig, p), c), in_seg(w, pref(w, ix, ig, q), c)]
        0 <= p < npart(w, ix) && 0 <= q < npart(w, ix) && p != q && in_seg(w, pref(w, ix, ig, p), c)
            ==> !in_seg(w, pref(w, ix, ig, q), c)
}

/// The index's invariant: valid shape, a well-formed subject table, every structure in blocks of
/// its own, and the table and the live rows agreeing in both directions.
pub open spec fn index_wf(blocks: &Blocks, w: Seq<u32>, ix: Ix, ig: IGeom) -> bool {
    &&& igeom_wf(ig)
    &&& table_wf(blocks, w, ix.d)
    &&& layout_ok(blocks, w, ix, ig)
    &&& table_to_rows(w, ix, ig)
    &&& rows_to_table(w, ix, ig)
}

/// Partition `p`'s record lies inside its record block, and records of different partitions in
/// one record block do not overlap.
pub proof fn lemma_record_range(ig: IGeom, p: int, q: int)
    requires
        igeom_wf(ig),
        0 <= p,
        0 <= q,
    ensures
        (p % ig.k as int) * rw(ig) + rw(ig) <= BLOCK_WORDS,
        0 <= (p % ig.k as int) * rw(ig),
        p != q && p / ig.k as int == q / ig.k as int ==> (p % ig.k as int) * rw(ig) + rw(ig) <= (q
            % ig.k as int) * rw(ig) || (q % ig.k as int) * rw(ig) + rw(ig) <= (p % ig.k as int) * rw(
            ig,
        ),
{
    let k = ig.k as int;
    let r = rw(ig);
    vstd::arithmetic::div_mod::lemma_fundamental_div_mod(p, k);
    vstd::arithmetic::div_mod::lemma_fundamental_div_mod(q, k);
    vstd::arithmetic::div_mod::lemma_mod_bound(p, k);
    vstd::arithmetic::div_mod::lemma_mod_bound(q, k);
    let a = p % k;
    let b = q % k;
    assert(a * r + r <= k * r) by (nonlinear_arith)
        requires
            0 <= a < k,
            0 <= r,
    ;
    assert(0 <= a * r) by (nonlinear_arith)
        requires
            0 <= a,
            0 <= r,
    ;
    if p != q && p / k == q / k {
        assert(a != b) by (nonlinear_arith)
            requires
                p == k * (p / k) + a,
                q == k * (q / k) + b,
                p / k == q / k,
                p != q,
        ;
        if a < b {
            assert(a * r + r <= b * r) by (nonlinear_arith)
                requires
                    a < b,
                    0 <= r,
            ;
        } else {
            assert(b * r + r <= a * r) by (nonlinear_arith)
                requires
                    b < a,
                    0 <= r,
            ;
        }
    }
}


/// A partition's record block is one of the record blocks in use.
pub proof fn lemma_rec_in_use(p: int, n: int, k: int)
    requires
        0 <= p < n,
        1 <= k,
    ensures
        0 <= p / k < (n + k - 1) / k,
{
    vstd::arithmetic::div_mod::lemma_fundamental_div_mod(p, k);
    vstd::arithmetic::div_mod::lemma_mod_bound(p, k);
    vstd::arithmetic::div_mod::lemma_div_pos_is_pos(p, k);
    vstd::arithmetic::div_mod::lemma_fundamental_div_mod(n + k - 1, k);
    vstd::arithmetic::div_mod::lemma_mod_bound(n + k - 1, k);
    assert(p / k < (n + k - 1) / k) by (nonlinear_arith)
        requires
            p == k * (p / k) + p % k,
            0 <= p % k < k,
            n + k - 1 == k * ((n + k - 1) / k) + (n + k - 1) % k,
            0 <= (n + k - 1) % k < k,
            p < n,
            1 <= k,
    ;
}

/// A subject-table operation keeps the index's layout and every partition's rows.
pub proof fn lemma_table_op_keeps(b0: Blocks, w0: Seq<u32>, b1: Blocks, w1: Seq<u32>, ix: Ix, ig: IGeom)
    requires
        igeom_wf(ig),
        layout_ok(&b0, w0, ix, ig),
        table_wf(&b1, w1, ix.d),
        crate::subject_table::outside_kept(b0, w0, b1, w1, ix.d),
    ensures
        layout_ok(&b1, w1, ix, ig),
        npart(w1, ix) == npart(w0, ix),
        forall|p: int|
            #![trigger pref(w1, ix, ig, p)]
            0 <= p < npart(w0, ix) ==> pref(w1, ix, ig, p) == pref(w0, ix, ig, p) && prows(
                w1,
                pref(w1, ix, ig, p),
                ig.pg,
            ) == prows(w0, pref(w0, ix, ig, p), ig.pg),
{
    reveal(layout_ok);
    reveal(crate::subject_table::outside_kept);
    let k = ig.k as int;
    assert(b0.owned(ix.root) && !in_table(w0, ix.d, ix.root));
    assert(bw(w1, ix.root) == bw(w0, ix.root));
    assert forall|j: int| #![trigger recblk(w1, ix, j)] 0 <= j < nrec(w1, ix, ig) implies b1.owned(recblk(w1, ix, j)) && recblk(w1, ix, j) != ix.root && !in_table(w1, ix.d, recblk(w1, ix, j)) by {
        assert(recblk(w0, ix, j) == recblk(w1, ix, j));
    }
    assert forall|p: int|
        #![trigger pref(w1, ix, ig, p)]
        0 <= p < npart(w0, ix) implies pref(w1, ix, ig, p) == pref(w0, ix, ig, p) && prows(w1, pref(w1, ix, ig, p), ig.pg)
            == prows(w0, pref(w0, ix, ig, p), ig.pg) && part_wf(&b1, w1, pref(w1, ix, ig, p), ig.pg) && forall|c: u32|
            #[trigger] in_seg(w1, pref(w1, ix, ig, p), c) == in_seg(w0, pref(w0, ix, ig, p), c) by {
        let pr = pref(w0, ix, ig, p);
        assert(pref(w1, ix, ig, p) == pr);
        assert(part_wf(&b0, w0, pr, ig.pg));
        lemma_rec_in_use(p, npart(w0, ix), k);
        assert(recblk(w0, ix, p / k) == pr.rb);
        assert(bw(w1, pr.rb) == bw(w0, pr.rb));
        assert forall|c: u32| #![trigger in_seg(w0, pr, c)] in_seg(w0, pr, c) implies b1.owned(c) && bw(w1, c) == bw(w0, c) by {
            let i = choose|i: int| 0 <= i < pnb(w0, pr) && #[trigger] pblk(w0, pr, i) == c;
            assert(b0.owned(c));
            assert(!in_table(w0, ix.d, c));
        }
        crate::partition::lemma_part_transfer(b0, w0, b1, w1, pr, ig.pg);
    }
    assert forall|p: int, c: u32|
        #![trigger in_seg(w1, pref(w1, ix, ig, p), c)]
        0 <= p < npart(w1, ix) && in_seg(w1, pref(w1, ix, ig, p), c) implies !in_table(w1, ix.d, c) && c != ix.root && forall|j: int|
            0 <= j < nrec(w1, ix, ig) ==> #[trigger] recblk(w1, ix, j) != c by {
        assert(pref(w1, ix, ig, p) == pref(w0, ix, ig, p));
        assert(in_seg(w0, pref(w0, ix, ig, p), c));
        let pr = pref(w0, ix, ig, p);
        let i = choose|i: int| 0 <= i < pnb(w0, pr) && #[trigger] pblk(w0, pr, i) == c;
        assert(b0.owned(c));
        assert forall|j: int| 0 <= j < nrec(w1, ix, ig) implies #[trigger] recblk(w1, ix, j) != c by {
            assert(recblk(w0, ix, j) == recblk(w1, ix, j));
        }
    }
    assert forall|p: int, q: int, c: u32|
        #![trigger in_seg(w1, pref(w1, ix, ig, p), c), in_seg(w1, pref(w1, ix, ig, q), c)]
        0 <= p < npart(w1, ix) && 0 <= q < npart(w1, ix) && p != q && in_seg(w1, pref(w1, ix, ig, p), c) implies !in_seg(
            w1,
            pref(w1, ix, ig, q),
            c,
        ) by {
        assert(pref(w1, ix, ig, p) == pref(w0, ix, ig, p));
        assert(pref(w1, ix, ig, q) == pref(w0, ix, ig, q));
        assert(in_seg(w0, pref(w0, ix, ig, p), c));
    }
    assert(b1.owned(ix.root) && !in_table(w1, ix.d, ix.root));
    assert(npart(w1, ix) == npart(w0, ix));
    assert forall|i: int, j: int| #![trigger recblk(w1, ix, i), recblk(w1, ix, j)] 0 <= i < j < nrec(w1, ix, ig) implies recblk(w1, ix, i) != recblk(w1, ix, j) by {
        assert(recblk(w0, ix, i) == recblk(w1, ix, i) && recblk(w0, ix, j) == recblk(w1, ix, j));
    }
    assert forall|p: int| #![trigger pref(w1, ix, ig, p)] 0 <= p < npart(w1, ix) implies part_wf(&b1, w1, pref(w1, ix, ig, p), ig.pg) by {}
}


/// An operation on partition `p` that keeps its own segments and touches nothing outside it keeps
/// the subject table, the layout and every other partition.
#[verifier::spinoff_prover]
#[verifier::rlimit(100)]
pub proof fn lemma_part_op_keeps(blocks: Blocks, w0: Seq<u32>, w1: Seq<u32>, ix: Ix, ig: IGeom, p: int)
    requires
        igeom_wf(ig),
        layout_ok(&blocks, w0, ix, ig),
        table_wf(&blocks, w0, ix.d),
        0 <= p < npart(w0, ix),
        part_wf(&blocks, w1, pref(w0, ix, ig, p), ig.pg),
        crate::partition::part_frame(&blocks, w0, w1, pref(w0, ix, ig, p), ig.pg),
        forall|c: u32| #[trigger] in_seg(w1, pref(w0, ix, ig, p), c) ==> in_seg(w0, pref(w0, ix, ig, p), c),
    ensures
        layout_ok(&blocks, w1, ix, ig),
        table_wf(&blocks, w1, ix.d),
        forall|k: Key| #[trigger] tget(w1, ix.d, k) == tget(w0, ix.d, k),
        forall|c: u32| #[trigger] in_table(w1, ix.d, c) == in_table(w0, ix.d, c),
        forall|q: int, c: u32|
            0 <= q < npart(w0, ix) && q != p ==> #[trigger] in_seg(w1, pref(w1, ix, ig, q), c) == in_seg(w0, pref(w0, ix, ig, q), c),
        forall|c: u32| #![trigger in_table(w0, ix.d, c)] in_table(w0, ix.d, c) ==> bw(w1, c) == bw(w0, c),
        npart(w1, ix) == npart(w0, ix),
        forall|q: int| 0 <= q < npart(w0, ix) ==> #[trigger] pref(w1, ix, ig, q) == pref(w0, ix, ig, q),
        forall|q: int|
            #![trigger pref(w1, ix, ig, q)]
            0 <= q < npart(w0, ix) && q != p ==> prows(w1, pref(w1, ix, ig, q), ig.pg) == prows(
                w0,
                pref(w0, ix, ig, q),
                ig.pg,
            ),
{
    reveal(layout_ok);
    let k = ig.k as int;
    let pr = pref(w0, ix, ig, p);
    lemma_rec_in_use(p, npart(w0, ix), k);
    assert(recblk(w0, ix, p / k) == pr.rb);
    // The root is neither p's record block nor one of its segments.
    assert(!crate::partition::in_part(w0, pr, ix.root)) by {
        if crate::partition::in_part(w0, pr, ix.root) && ix.root != pr.rb {
            let i = choose|i: int| 0 <= i < pnb(w0, pr) && #[trigger] pblk(w0, pr, i) == ix.root;
            assert(in_seg(w0, pr, ix.root));
        }
    }
    assert(bw(w1, ix.root) == bw(w0, ix.root));
    assert(npart(w1, ix) == npart(w0, ix));
    assert forall|q: int| 0 <= q < npart(w0, ix) implies #[trigger] pref(w1, ix, ig, q) == pref(w0, ix, ig, q) by {}
    // The table's blocks are outside p.
    assert forall|c: u32| #![trigger in_table(w0, ix.d, c)] in_table(w0, ix.d, c) implies blocks.owned(c) && bw(w1, c) == bw(w0, c) by {
        assert(blocks.owned(c)) by {
            if c == ix.d {
            } else {
                let x = choose|x: int|
                    0 <= x < crate::subject_table::nslots(crate::subject_table::depth(w0, ix.d)) && #[trigger] crate::subject_table::dir_at(w0, ix.d, x) == c;
            }
        }
        assert(c != pr.rb);
        if crate::partition::in_part(w0, pr, c) {
            let i = choose|i: int| 0 <= i < pnb(w0, pr) && #[trigger] pblk(w0, pr, i) == c;
            assert(in_seg(w0, pr, c));
        }
    }
    crate::subject_table::lemma_table_transfer(blocks, w0, blocks, w1, ix.d);
    // Every other partition keeps its record words and segments.
    assert forall|q: int|
        #![trigger pref(w1, ix, ig, q)]
        0 <= q < npart(w0, ix) && q != p implies prows(w1, pref(w1, ix, ig, q), ig.pg) == prows(w0, pref(w0, ix, ig, q), ig.pg)
            && part_wf(&blocks, w1, pref(w1, ix, ig, q), ig.pg) && forall|c: u32| #[trigger] in_seg(w1, pref(w1, ix, ig, q), c)
            == in_seg(w0, pref(w0, ix, ig, q), c) by {
        let qr = pref(w0, ix, ig, q);
        lemma_rec_in_use(q, npart(w0, ix), k);
        assert(recblk(w0, ix, q / k) == qr.rb);
        assert(part_wf(&blocks, w0, qr, ig.pg));
        lemma_record_range(ig, p, q);
        if qr.rb == pr.rb {
            // Distinct record blocks, so q shares p's record block index and the records are apart.
            assert(q / k == p / k) by {
                if q / k < p / k {
                    assert(recblk(w0, ix, q / k) != recblk(w0, ix, p / k));
                } else if p / k < q / k {
                    assert(recblk(w0, ix, p / k) != recblk(w0, ix, q / k));
                }
            }
            lemma_record_range(ig, q, p);
            assert(pr.ro as int == (p % k) * rw(ig));
            assert(qr.ro as int == (q % k) * rw(ig));
            assert forall|x: int| qr.ro <= x < qr.ro + 3 + ig.pg.maxb implies #[trigger] bw(w1, qr.rb)[x] == bw(w0, qr.rb)[x] by {
                assert(0 <= x < BLOCK_WORDS);
                assert(!(pr.ro <= x < pr.ro + 3 + ig.pg.maxb));
            }
        } else {
            assert(!crate::partition::in_part(w0, pr, qr.rb)) by {
                if crate::partition::in_part(w0, pr, qr.rb) {
                    let i = choose|i: int| 0 <= i < pnb(w0, pr) && #[trigger] pblk(w0, pr, i) == qr.rb;
                    assert(in_seg(w0, pr, qr.rb));
                    assert(recblk(w0, ix, q / k) != qr.rb);
                }
            }
            assert(blocks.owned(qr.rb));
            assert(bw(w1, qr.rb) == bw(w0, qr.rb));
        }
        assert forall|c: u32| #![trigger in_seg(w0, qr, c)] in_seg(w0, qr, c) implies blocks.owned(c) && bw(w1, c) == bw(w0, c) by {
            let i = choose|i: int| 0 <= i < pnb(w0, qr) && #[trigger] pblk(w0, qr, i) == c;
            assert(c != pr.rb);
            assert(!in_seg(w0, pr, c));
            if crate::partition::in_part(w0, pr, c) {
                let i2 = choose|i2: int| 0 <= i2 < pnb(w0, pr) && #[trigger] pblk(w0, pr, i2) == c;
                assert(in_seg(w0, pr, c));
            }
        }
        crate::partition::lemma_part_transfer(blocks, w0, blocks, w1, qr, ig.pg);
    }
    assert forall|j: int| #![trigger recblk(w1, ix, j)] 0 <= j < nrec(w1, ix, ig) implies blocks.owned(recblk(w1, ix, j)) && recblk(w1, ix, j) != ix.root && !in_table(w1, ix.d, recblk(w1, ix, j)) by {
        assert(recblk(w0, ix, j) == recblk(w1, ix, j));
    }
    assert forall|i: int, j: int| #![trigger recblk(w1, ix, i), recblk(w1, ix, j)] 0 <= i < j < nrec(w1, ix, ig) implies recblk(w1, ix, i) != recblk(w1, ix, j) by {
        assert(recblk(w0, ix, i) == recblk(w1, ix, i) && recblk(w0, ix, j) == recblk(w1, ix, j));
    }
    assert forall|q: int| #![trigger pref(w1, ix, ig, q)] 0 <= q < npart(w1, ix) implies part_wf(&blocks, w1, pref(w1, ix, ig, q), ig.pg) by {
        if q == p {
            assert(pref(w1, ix, ig, q) == pr);
        }
    }
    assert forall|q: int, c: u32|
        #![trigger in_seg(w1, pref(w1, ix, ig, q), c)]
        0 <= q < npart(w1, ix) && in_seg(w1, pref(w1, ix, ig, q), c) implies !in_table(w1, ix.d, c) && c != ix.root && forall|j: int|
            0 <= j < nrec(w1, ix, ig) ==> #[trigger] recblk(w1, ix, j) != c by {
        assert(pref(w1, ix, ig, q) == pref(w0, ix, ig, q));
        assert(in_seg(w0, pref(w0, ix, ig, q), c));
        assert forall|j: int| 0 <= j < nrec(w1, ix, ig) implies #[trigger] recblk(w1, ix, j) != c by {
            assert(recblk(w0, ix, j) == recblk(w1, ix, j));
        }
    }
    assert forall|q1: int, q2: int, c: u32|
        #![trigger in_seg(w1, pref(w1, ix, ig, q1), c), in_seg(w1, pref(w1, ix, ig, q2), c)]
        0 <= q1 < npart(w1, ix) && 0 <= q2 < npart(w1, ix) && q1 != q2 && in_seg(w1, pref(w1, ix, ig, q1), c) implies !in_seg(
            w1,
            pref(w1, ix, ig, q2),
            c,
        ) by {
        assert(pref(w1, ix, ig, q1) == pref(w0, ix, ig, q1));
        assert(pref(w1, ix, ig, q2) == pref(w0, ix, ig, q2));
        assert(in_seg(w0, pref(w0, ix, ig, q1), c));
    }
    assert(blocks.owned(ix.root) && !in_table(w1, ix.d, ix.root));
}

/// An operation on partition `p` that may allocate fresh segments, and keeps every block outside
/// the partition, keeps the subject table, the layout and every other partition.
#[verifier::spinoff_prover]
#[verifier::rlimit(100)]
pub proof fn lemma_part_grow_keeps(b0: Blocks, w0: Seq<u32>, blocks: Blocks, w1: Seq<u32>, ix: Ix, ig: IGeom, p: int)
    requires
        igeom_wf(ig),
        layout_ok(&b0, w0, ix, ig),
        table_wf(&b0, w0, ix.d),
        0 <= p < npart(w0, ix),
        part_wf(&blocks, w1, pref(w0, ix, ig, p), ig.pg),
        crate::partition::part_kept(b0, w0, blocks, w1, pref(w0, ix, ig, p), ig.pg),
        crate::partition::seg_fresh(b0, w0, w1, pref(w0, ix, ig, p)),
        blocks.wf(w1),
        forall|c: u32| b0.owned(c) ==> #[trigger] blocks.owned(c),
    ensures
        layout_ok(&blocks, w1, ix, ig),
        table_wf(&blocks, w1, ix.d),
        forall|k: Key| #[trigger] tget(w1, ix.d, k) == tget(w0, ix.d, k),
        forall|c: u32| #![trigger in_table(w0, ix.d, c)] in_table(w0, ix.d, c) ==> bw(w1, c) == bw(w0, c),
        npart(w1, ix) == npart(w0, ix),
        forall|q: int| 0 <= q < npart(w0, ix) ==> #[trigger] pref(w1, ix, ig, q) == pref(w0, ix, ig, q),
        forall|q: int|
            #![trigger pref(w1, ix, ig, q)]
            0 <= q < npart(w0, ix) && q != p ==> prows(w1, pref(w1, ix, ig, q), ig.pg) == prows(
                w0,
                pref(w0, ix, ig, q),
                ig.pg,
            ),
{
    reveal(layout_ok);
    let k = ig.k as int;
    let pr = pref(w0, ix, ig, p);
    lemma_rec_in_use(p, npart(w0, ix), k);
    assert(recblk(w0, ix, p / k) == pr.rb);
    // The root is neither p's record block nor one of its segments.
    assert(!crate::partition::in_part(w0, pr, ix.root)) by {
        if crate::partition::in_part(w0, pr, ix.root) && ix.root != pr.rb {
            let i = choose|i: int| 0 <= i < pnb(w0, pr) && #[trigger] pblk(w0, pr, i) == ix.root;
            assert(in_seg(w0, pr, ix.root));
        }
    }
    assert(bw(w1, ix.root) == bw(w0, ix.root));
    assert(npart(w1, ix) == npart(w0, ix));
    assert forall|q: int| 0 <= q < npart(w0, ix) implies #[trigger] pref(w1, ix, ig, q) == pref(w0, ix, ig, q) by {}
    // The table's blocks are outside p.
    assert forall|c: u32| #![trigger in_table(w0, ix.d, c)] in_table(w0, ix.d, c) implies blocks.owned(c) && bw(w1, c) == bw(w0, c) by {
        assert(b0.owned(c)) by {
            if c == ix.d {
            } else {
                let x = choose|x: int|
                    0 <= x < crate::subject_table::nslots(crate::subject_table::depth(w0, ix.d)) && #[trigger] crate::subject_table::dir_at(w0, ix.d, x) == c;
            }
        }
        assert(c != pr.rb);
        if crate::partition::in_part(w0, pr, c) {
            let i = choose|i: int| 0 <= i < pnb(w0, pr) && #[trigger] pblk(w0, pr, i) == c;
            assert(in_seg(w0, pr, c));
        }
    }
    crate::subject_table::lemma_table_transfer(b0, w0, blocks, w1, ix.d);
    // Every other partition keeps its record words and segments.
    assert forall|q: int|
        #![trigger pref(w1, ix, ig, q)]
        0 <= q < npart(w0, ix) && q != p implies prows(w1, pref(w1, ix, ig, q), ig.pg) == prows(w0, pref(w0, ix, ig, q), ig.pg)
            && part_wf(&blocks, w1, pref(w1, ix, ig, q), ig.pg) && forall|c: u32| #[trigger] in_seg(w1, pref(w1, ix, ig, q), c)
            == in_seg(w0, pref(w0, ix, ig, q), c) by {
        let qr = pref(w0, ix, ig, q);
        lemma_rec_in_use(q, npart(w0, ix), k);
        assert(recblk(w0, ix, q / k) == qr.rb);
        assert(part_wf(&b0, w0, qr, ig.pg));
        lemma_record_range(ig, p, q);
        if qr.rb == pr.rb {
            // Distinct record blocks, so q shares p's record block index and the records are apart.
            assert(q / k == p / k) by {
                if q / k < p / k {
                    assert(recblk(w0, ix, q / k) != recblk(w0, ix, p / k));
                } else if p / k < q / k {
                    assert(recblk(w0, ix, p / k) != recblk(w0, ix, q / k));
                }
            }
            lemma_record_range(ig, q, p);
            assert(pr.ro as int == (p % k) * rw(ig));
            assert(qr.ro as int == (q % k) * rw(ig));
            assert forall|x: int| qr.ro <= x < qr.ro + 3 + ig.pg.maxb implies #[trigger] bw(w1, qr.rb)[x] == bw(w0, qr.rb)[x] by {
                assert(0 <= x < BLOCK_WORDS);
                assert(!(pr.ro <= x < pr.ro + 3 + ig.pg.maxb));
            }
        } else {
            assert(!crate::partition::in_part(w0, pr, qr.rb)) by {
                if crate::partition::in_part(w0, pr, qr.rb) {
                    let i = choose|i: int| 0 <= i < pnb(w0, pr) && #[trigger] pblk(w0, pr, i) == qr.rb;
                    assert(in_seg(w0, pr, qr.rb));
                    assert(recblk(w0, ix, q / k) != qr.rb);
                }
            }
            assert(b0.owned(qr.rb));
            assert(bw(w1, qr.rb) == bw(w0, qr.rb));
        }
        assert forall|c: u32| #![trigger in_seg(w0, qr, c)] in_seg(w0, qr, c) implies blocks.owned(c) && bw(w1, c) == bw(w0, c) by {
            let i = choose|i: int| 0 <= i < pnb(w0, qr) && #[trigger] pblk(w0, qr, i) == c;
            assert(c != pr.rb);
            assert(!in_seg(w0, pr, c));
            if crate::partition::in_part(w0, pr, c) {
                let i2 = choose|i2: int| 0 <= i2 < pnb(w0, pr) && #[trigger] pblk(w0, pr, i2) == c;
                assert(in_seg(w0, pr, c));
            }
        }
        crate::partition::lemma_part_transfer(b0, w0, blocks, w1, qr, ig.pg);
    }
    assert forall|j: int| #![trigger recblk(w1, ix, j)] 0 <= j < nrec(w1, ix, ig) implies blocks.owned(recblk(w1, ix, j)) && recblk(w1, ix, j) != ix.root && !in_table(w1, ix.d, recblk(w1, ix, j)) by {
        assert(recblk(w0, ix, j) == recblk(w1, ix, j));
    }
    assert forall|i: int, j: int| #![trigger recblk(w1, ix, i), recblk(w1, ix, j)] 0 <= i < j < nrec(w1, ix, ig) implies recblk(w1, ix, i) != recblk(w1, ix, j) by {
        assert(recblk(w0, ix, i) == recblk(w1, ix, i) && recblk(w0, ix, j) == recblk(w1, ix, j));
    }
    assert forall|q: int| #![trigger pref(w1, ix, ig, q)] 0 <= q < npart(w1, ix) implies part_wf(&blocks, w1, pref(w1, ix, ig, q), ig.pg) by {
        if q == p {
            assert(pref(w1, ix, ig, q) == pr);
        }
    }
    assert forall|q: int, c: u32|
        #![trigger in_seg(w1, pref(w1, ix, ig, q), c)]
        0 <= q < npart(w1, ix) && in_seg(w1, pref(w1, ix, ig, q), c) implies !in_table(w1, ix.d, c) && c != ix.root && forall|j: int|
            0 <= j < nrec(w1, ix, ig) ==> #[trigger] recblk(w1, ix, j) != c by {
        assert(pref(w1, ix, ig, q) == pref(w0, ix, ig, q));
        assert forall|j: int| 0 <= j < nrec(w1, ix, ig) implies #[trigger] recblk(w1, ix, j) != c by {
            assert(recblk(w0, ix, j) == recblk(w1, ix, j));
            if !in_seg(w0, pref(w0, ix, ig, q), c) {
                assert(q == p);
                assert(!b0.owned(c));
            }
        }
        if !in_seg(w0, pref(w0, ix, ig, q), c) {
            assert(q == p);
            assert(!b0.owned(c));
            assert(!in_table(w0, ix.d, c)) by {
                if in_table(w0, ix.d, c) && c != ix.d {
                    let x = choose|x: int|
                        0 <= x < crate::subject_table::nslots(crate::subject_table::depth(w0, ix.d)) && #[trigger] crate::subject_table::dir_at(w0, ix.d, x) == c;
                }
            }
        }
    }
    assert forall|q1: int, q2: int, c: u32|
        #![trigger in_seg(w1, pref(w1, ix, ig, q1), c), in_seg(w1, pref(w1, ix, ig, q2), c)]
        0 <= q1 < npart(w1, ix) && 0 <= q2 < npart(w1, ix) && q1 != q2 && in_seg(w1, pref(w1, ix, ig, q1), c) implies !in_seg(
            w1,
            pref(w1, ix, ig, q2),
            c,
        ) by {
        assert(pref(w1, ix, ig, q1) == pref(w0, ix, ig, q1));
        assert(pref(w1, ix, ig, q2) == pref(w0, ix, ig, q2));
        if in_seg(w1, pref(w1, ix, ig, q2), c) {
            // One of the two is not p, so c was its segment before, hence owned; so c is not fresh.
            if q1 == p {
                assert(in_seg(w0, pref(w0, ix, ig, q2), c));
                let i2 = choose|i2: int| 0 <= i2 < pnb(w0, pref(w0, ix, ig, q2)) && #[trigger] pblk(w0, pref(w0, ix, ig, q2), i2) == c;
                assert(part_wf(&b0, w0, pref(w0, ix, ig, q2), ig.pg));
                assert(in_seg(w0, pref(w0, ix, ig, q1), c));
            } else {
                assert(in_seg(w0, pref(w0, ix, ig, q1), c));
                if q2 == p {
                    let i1 = choose|i1: int| 0 <= i1 < pnb(w0, pref(w0, ix, ig, q1)) && #[trigger] pblk(w0, pref(w0, ix, ig, q1), i1) == c;
                    assert(part_wf(&b0, w0, pref(w0, ix, ig, q1), ig.pg));
                    assert(in_seg(w0, pref(w0, ix, ig, q2), c));
                }
            }
        }
    }
    assert(blocks.owned(ix.root) && !in_table(w1, ix.d, ix.root));
    assert forall|q: int| #![trigger pref(w1, ix, ig, q)] 0 <= q < npart(w1, ix) implies part_wf(&blocks, w1, pref(w1, ix, ig, q), ig.pg) by {
        if q == p {
            assert(pref(w1, ix, ig, q) == pr);
        }
    }
}


/// What the index holds for a subject: its stamp, and its row's payload when it is live.
pub open spec fn iview(w: Seq<u32>, ix: Ix, ig: IGeom, k: Key) -> Option<(u64, Option<Seq<u32>>)> {
    match tget(w, ix.d, k) {
        None => None,
        Some(v) => Some(
            (
                v.stamp,
                if v.part == DELETED {
                    None
                } else {
                    Some(prows(w, pref(w, ix, ig, v.part as int), ig.pg)[v.slot as int].payload)
                },
            ),
        ),
    }
}

/// After marking `key` deleted (and its old row dead, if it had one) the correspondence holds and
/// every other subject's view is unchanged.
#[verifier::spinoff_prover]
#[verifier::rlimit(100)]
pub proof fn lemma_remove_bij(w0: Seq<u32>, w2: Seq<u32>, ix: Ix, ig: IGeom, key: Key, stamp: u64)
    requires
        table_to_rows(w0, ix, ig),
        rows_to_table(w0, ix, ig),
        npart(w0, ix) < DELETED,
        npart(w2, ix) == npart(w0, ix),
        forall|p: int| 0 <= p < npart(w0, ix) ==> #[trigger] pref(w2, ix, ig, p) == pref(w0, ix, ig, p),
        tget(w2, ix.d, key) == Some(Val { stamp, part: DELETED, slot: 0 }),
        forall|k2: Key| k2 != key ==> #[trigger] tget(w2, ix.d, k2) == tget(w0, ix.d, k2),
        tget(w0, ix.d, key) is Some && tget(w0, ix.d, key)->0.part != DELETED ==> {
            let v = tget(w0, ix.d, key)->0;
            &&& prows(w2, pref(w0, ix, ig, v.part as int), ig.pg) == prows(w0, pref(w0, ix, ig, v.part as int), ig.pg).update(
                v.slot as int,
                crate::rows::Row { dead: true, ..prows(w0, pref(w0, ix, ig, v.part as int), ig.pg)[v.slot as int] },
            )
            &&& forall|q: int|
                #![trigger pref(w0, ix, ig, q)]
                0 <= q < npart(w0, ix) && q != v.part ==> prows(w2, pref(w0, ix, ig, q), ig.pg) == prows(
                    w0,
                    pref(w0, ix, ig, q),
                    ig.pg,
                )
        },
        !(tget(w0, ix.d, key) is Some && tget(w0, ix.d, key)->0.part != DELETED) ==> forall|q: int|
            #![trigger pref(w0, ix, ig, q)]
            0 <= q < npart(w0, ix) ==> prows(w2, pref(w0, ix, ig, q), ig.pg) == prows(w0, pref(w0, ix, ig, q), ig.pg),
    ensures
        table_to_rows(w2, ix, ig),
        rows_to_table(w2, ix, ig),
        forall|k2: Key| k2 != key ==> #[trigger] iview(w2, ix, ig, k2) == iview(w0, ix, ig, k2),
{
    reveal(table_to_rows);
    reveal(rows_to_table);
    let had = tget(w0, ix.d, key) is Some && tget(w0, ix.d, key)->0.part != DELETED;
    let p0 = if had { tget(w0, ix.d, key)->0.part as int } else { -1 };
    let s0 = if had { tget(w0, ix.d, key)->0.slot as int } else { -1 };
    // Rows of w2: the same rows, with (p0, s0) dead; payloads and keys never change.
    assert forall|p: int, s: int|
        0 <= p < npart(w0, ix) && 0 <= s < prows(w0, pref(w0, ix, ig, p), ig.pg).len() implies #[trigger] prows(w2, pref(w0, ix, ig, p), ig.pg)[s]
            == if p == p0 && s == s0 {
            crate::rows::Row { dead: true, ..prows(w0, pref(w0, ix, ig, p), ig.pg)[s] }
        } else {
            prows(w0, pref(w0, ix, ig, p), ig.pg)[s]
        } by {
        assert(pref(w0, ix, ig, p) == pref(w0, ix, ig, p));
    }
    assert forall|p: int| 0 <= p < npart(w0, ix) implies #[trigger] prows(w2, pref(w0, ix, ig, p), ig.pg).len() == prows(w0, pref(w0, ix, ig, p), ig.pg).len() by {
        assert(pref(w0, ix, ig, p) == pref(w0, ix, ig, p));
    }
    assert forall|k: Key|
        #![trigger tget(w2, ix.d, k)]
        tget(w2, ix.d, k) is Some && tget(w2, ix.d, k)->0.part != DELETED implies {
            let v = tget(w2, ix.d, k)->0;
            &&& (v.part as int) < npart(w2, ix)
            &&& (v.slot as int) < prows(w2, pref(w2, ix, ig, v.part as int), ig.pg).len()
            &&& prows(w2, pref(w2, ix, ig, v.part as int), ig.pg)[v.slot as int].key == k
            &&& !prows(w2, pref(w2, ix, ig, v.part as int), ig.pg)[v.slot as int].dead
        } by {
        assert(k != key);
        let v = tget(w0, ix.d, k)->0;
        assert(tget(w0, ix.d, k) is Some);
        let p = v.part as int;
        assert(pref(w2, ix, ig, p) == pref(w0, ix, ig, p));
        if had && p == p0 && v.slot as int == s0 {
            assert(tget(w0, ix.d, key) is Some);
        }
    }
    assert forall|p: int, s: int|
        #![trigger prows(w2, pref(w2, ix, ig, p), ig.pg)[s]]
        0 <= p < npart(w2, ix) && 0 <= s < prows(w2, pref(w2, ix, ig, p), ig.pg).len() && !prows(w2, pref(w2, ix, ig, p), ig.pg)[s].dead implies {
            let k = prows(w2, pref(w2, ix, ig, p), ig.pg)[s].key;
            &&& tget(w2, ix.d, k) is Some
            &&& tget(w2, ix.d, k)->0.part == p
            &&& tget(w2, ix.d, k)->0.slot == s
        } by {
        assert(pref(w2, ix, ig, p) == pref(w0, ix, ig, p));
        let r0 = prows(w0, pref(w0, ix, ig, p), ig.pg)[s];
        assert(!(p == p0 && s == s0));
        assert(!r0.dead);
        let k = r0.key;
        assert(tget(w0, ix.d, k) is Some && tget(w0, ix.d, k)->0.part == p && tget(w0, ix.d, k)->0.slot == s);
        if k == key {
            assert(had);
        }
    }
    assert forall|k2: Key| k2 != key implies #[trigger] iview(w2, ix, ig, k2) == iview(w0, ix, ig, k2) by {
        if tget(w0, ix.d, k2) is Some && tget(w0, ix.d, k2)->0.part != DELETED {
            let v = tget(w0, ix.d, k2)->0;
            assert(pref(w2, ix, ig, v.part as int) == pref(w0, ix, ig, v.part as int));
        }
    }
}


/// Partition counts and record blocks: `n` partitions use `ceil(n / K)` record blocks, and the
/// `n`th one goes to record block `n / K`, which is new exactly when `n % K == 0`.
pub proof fn lemma_nrec_step(n: int, k: int)
    requires
        0 <= n,
        1 <= k,
    ensures
        (n + 1 + k - 1) / k == n / k + 1,
        n % k == 0 ==> (n + k - 1) / k == n / k,
        n % k != 0 ==> (n + k - 1) / k == n / k + 1,
        0 <= n % k < k,
{
    vstd::arithmetic::div_mod::lemma_fundamental_div_mod(n, k);
    vstd::arithmetic::div_mod::lemma_mod_bound(n, k);
    let q = n / k;
    let r = n % k;
    // n + k = k * (q + 1) + r, so (n + k) / k = q + 1.
    vstd::arithmetic::div_mod::lemma_fundamental_div_mod(n + k, k);
    vstd::arithmetic::div_mod::lemma_mod_bound(n + k, k);
    assert((n + k) / k == q + 1) by {
        vstd::arithmetic::div_mod::lemma_div_multiples_vanish_fancy(q + 1, r, k);
        assert(n + k == k * (q + 1) + r) by (nonlinear_arith)
            requires
                n == k * q + r,
        ;
    }
    if r == 0 {
        assert((n + k - 1) / k == q) by {
            vstd::arithmetic::div_mod::lemma_div_multiples_vanish_fancy(q, k - 1, k);
            assert(n + k - 1 == k * q + (k - 1)) by (nonlinear_arith)
                requires
                    n == k * q,
            ;
        }
    } else {
        assert((n + k - 1) / k == q + 1) by {
            vstd::arithmetic::div_mod::lemma_div_multiples_vanish_fancy(q + 1, r - 1, k);
            assert(n + k - 1 == k * (q + 1) + (r - 1)) by (nonlinear_arith)
                requires
                    n == k * q + r,
            ;
        }
    }
}

/// Adding partition `n` at `pr` keeps an old partition `q < n` as it was.
#[verifier::spinoff_prover]
#[verifier::rlimit(100)]
pub proof fn lemma_added_keeps_old(b: Blocks, w0: Seq<u32>, w: Seq<u32>, ix: Ix, ig: IGeom, pr: PRef, q: int)
    requires
        igeom_wf(ig),
        layout_ok(&b, w0, ix, ig),
        0 <= q < npart(w0, ix),
        npart(w0, ix) < ig.k * (BLOCK_WORDS - 1),
        pr.rb != ix.root,
        forall|p: int, c: u32| 0 <= p < npart(w0, ix) && #[trigger] in_seg(w0, pref(w0, ix, ig, p), c) ==> c != pr.rb,
        npart(w0, ix) % ig.k as int != 0 ==> pr.rb == recblk(w0, ix, npart(w0, ix) / ig.k as int),
        npart(w0, ix) % ig.k as int == 0 ==> forall|j: int| 0 <= j < npart(w0, ix) / ig.k as int ==> #[trigger] recblk(w0, ix, j) != pr.rb,
        pr.ro == ((npart(w0, ix) % ig.k as int) * rw(ig)) as u64,
        pref(w, ix, ig, q) == pref(w0, ix, ig, q),
        forall|x: int| 0 <= x < BLOCK_WORDS && !(pr.ro <= x < pr.ro + rw(ig)) ==> #[trigger] bw(w, pr.rb)[x] == bw(w0, pr.rb)[x],
        forall|c: u32| #![trigger bw(w, c)] c != ix.root && c != pr.rb && b.owned(c) ==> bw(w, c) == bw(w0, c),
        b.wf(w),
    ensures
        part_wf(&b, w, pref(w, ix, ig, q), ig.pg),
        prows(w, pref(w, ix, ig, q), ig.pg) == prows(w0, pref(w0, ix, ig, q), ig.pg),
        forall|c: u32| #[trigger] in_seg(w, pref(w, ix, ig, q), c) == in_seg(w0, pref(w0, ix, ig, q), c),
{
    reveal(layout_ok);
    let n = npart(w0, ix);
    let k = ig.k as int;
    let j = n / k;
    let qr = pref(w0, ix, ig, q);
    lemma_rec_in_use(q, n, k);
    assert(part_wf(&b, w0, qr, ig.pg));
    assert(recblk(w0, ix, q / k) == qr.rb);
    lemma_record_range(ig, q, n);
    lemma_record_range(ig, q, q);
    lemma_record_range(ig, n, n);
    lemma_nrec_step(n, k);
    assert(qr.ro as int == (q % k) * rw(ig));
    assert(pr.ro as int == (n % k) * rw(ig));
    if qr.rb == pr.rb {
        assert(q / k == j) by {
            if n % k == 0 {
                assert(recblk(w0, ix, q / k) != pr.rb);
            } else {
                if q / k < j {
                    assert(recblk(w0, ix, q / k) != recblk(w0, ix, j));
                } else if q / k > j {
                    assert(recblk(w0, ix, j) != recblk(w0, ix, q / k));
                }
            }
        }
    }
    assert forall|x: int| qr.ro <= x < qr.ro + 3 + ig.pg.maxb implies #[trigger] bw(w, qr.rb)[x] == bw(w0, qr.rb)[x] by {
        if qr.rb == pr.rb {
            assert(!(pr.ro <= x < pr.ro + rw(ig)));
        } else {
            assert(qr.rb != ix.root);
        }
    }
    assert forall|c: u32| #![trigger in_seg(w0, qr, c)] in_seg(w0, qr, c) implies b.owned(c) && bw(w, c) == bw(w0, c) by {
        let ii = choose|ii: int| 0 <= ii < pnb(w0, qr) && #[trigger] pblk(w0, qr, ii) == c;
        assert(c != pr.rb);
        assert(c != ix.root);
    }
    crate::partition::lemma_part_transfer(b, w0, b, w, qr, ig.pg);
}

/// A new, empty partition `n` whose record sits at `pr` (record `n % K` of record block `n / K`)
/// extends a well-formed index to a well-formed index with the same subjects.
#[verifier::spinoff_prover]
#[verifier::rlimit(200)]
pub proof fn lemma_partition_added(b: Blocks, w0: Seq<u32>, w: Seq<u32>, ix: Ix, ig: IGeom, pr: PRef)
    requires
        index_wf(&b, w0, ix, ig),
        npart(w0, ix) < ig.k * (BLOCK_WORDS - 1),
        b.owned(pr.rb),
        pr.rb != ix.root,
        !in_table(w0, ix.d, pr.rb),
        forall|p: int, c: u32| 0 <= p < npart(w0, ix) && #[trigger] in_seg(w0, pref(w0, ix, ig, p), c) ==> c != pr.rb,
        npart(w0, ix) % ig.k as int != 0 ==> pr.rb == recblk(w0, ix, npart(w0, ix) / ig.k as int),
        npart(w0, ix) % ig.k as int == 0 ==> forall|j: int| 0 <= j < npart(w0, ix) / ig.k as int ==> #[trigger] recblk(w0, ix, j) != pr.rb,
        pr.ro == ((npart(w0, ix) % ig.k as int) * rw(ig)) as u64,
        part_wf(&b, w, pr, ig.pg),
        prows(w, pr, ig.pg).len() == 0,
        pnb(w, pr) == 0,
        bw(w, ix.root)[0] == npart(w0, ix) + 1,
        bw(w, ix.root)[1 + npart(w0, ix) / ig.k as int] == pr.rb,
        forall|x: int| 1 <= x < BLOCK_WORDS && x != 1 + npart(w0, ix) / ig.k as int ==> #[trigger] bw(w, ix.root)[x] == bw(w0, ix.root)[x],
        forall|x: int| 0 <= x < BLOCK_WORDS && !(pr.ro <= x < pr.ro + rw(ig)) ==> #[trigger] bw(w, pr.rb)[x] == bw(w0, pr.rb)[x],
        forall|c: u32| #![trigger bw(w, c)] c != ix.root && c != pr.rb && b.owned(c) ==> bw(w, c) == bw(w0, c),
        b.wf(w),
    ensures
        index_wf(&b, w, ix, ig),
        npart(w, ix) == npart(w0, ix) + 1,
        forall|key: Key| #[trigger] iview(w, ix, ig, key) == iview(w0, ix, ig, key),
        pref(w, ix, ig, npart(w0, ix)) == pr,
{
    reveal(layout_ok);
    let n = npart(w0, ix);
    let k = ig.k as int;
    let j = n / k;
    lemma_nrec_step(n, k);
    lemma_record_range(ig, n, n);
    vstd::arithmetic::div_mod::lemma_fundamental_div_mod(n, k);
    assert(j < BLOCK_WORDS - 1) by (nonlinear_arith)
        requires
            n == k * j + n % k,
            0 <= n % k,
            n < k * (BLOCK_WORDS - 1),
            k >= 1,
    ;
    assert(nrec(w, ix, ig) == j + 1);
    assert(n % k == 0 ==> nrec(w0, ix, ig) == j);
    assert(n % k != 0 ==> nrec(w0, ix, ig) == j + 1);
    assert forall|jj: int| 0 <= jj < j implies #[trigger] recblk(w, ix, jj) == recblk(w0, ix, jj) by {}
    assert(recblk(w, ix, j) == pr.rb);
    assert(n % k != 0 ==> recblk(w, ix, j) == recblk(w0, ix, j));
    assert forall|jj: int| 0 <= jj < nrec(w0, ix, ig) implies #[trigger] recblk(w, ix, jj) == recblk(w0, ix, jj) by {}
    assert(pref(w, ix, ig, n) == pr);
    // Old partitions keep their record location.
    assert forall|q: int| 0 <= q < n implies #[trigger] pref(w, ix, ig, q) == pref(w0, ix, ig, q) by {
        lemma_rec_in_use(q, n, k);
    }
    // The table's blocks are neither the root nor the record block.
    assert forall|c: u32| #![trigger in_table(w0, ix.d, c)] in_table(w0, ix.d, c) implies b.owned(c) && bw(w, c) == bw(w0, c) by {
        if c != ix.d {
            let x = choose|x: int|
                0 <= x < crate::subject_table::nslots(crate::subject_table::depth(w0, ix.d)) && #[trigger] crate::subject_table::dir_at(w0, ix.d, x) == c;
        }
    }
    crate::subject_table::lemma_table_transfer(b, w0, b, w, ix.d);
    // Old partitions keep their record words and segments.
    assert forall|q: int|
        #![trigger pref(w, ix, ig, q)]
        0 <= q < n implies part_wf(&b, w, pref(w, ix, ig, q), ig.pg) && prows(w, pref(w, ix, ig, q), ig.pg) == prows(w0, pref(w0, ix, ig, q), ig.pg)
            && forall|c: u32| #[trigger] in_seg(w, pref(w, ix, ig, q), c) == in_seg(w0, pref(w0, ix, ig, q), c) by {
        lemma_added_keeps_old(b, w0, w, ix, ig, pr, q);
    }
    assert(forall|c: u32| !in_seg(w, pr, c));
    assert(layout_ok(&b, w, ix, ig)) by {
        assert forall|jj: int| #![trigger recblk(w, ix, jj)] 0 <= jj < nrec(w, ix, ig) implies b.owned(recblk(w, ix, jj)) && recblk(w, ix, jj) != ix.root
            && !in_table(w, ix.d, recblk(w, ix, jj)) by {
            if jj < nrec(w0, ix, ig) {
                assert(recblk(w, ix, jj) == recblk(w0, ix, jj));
            }
        }
        assert forall|i1: int, i2: int| #![trigger recblk(w, ix, i1), recblk(w, ix, i2)] 0 <= i1 < i2 < nrec(w, ix, ig) implies recblk(w, ix, i1) != recblk(w, ix, i2) by {
            if i2 < nrec(w0, ix, ig) {
                assert(recblk(w, ix, i1) == recblk(w0, ix, i1) && recblk(w, ix, i2) == recblk(w0, ix, i2));
            } else {
                assert(i2 == j && n % k == 0);
                assert(recblk(w, ix, i1) == recblk(w0, ix, i1));
            }
        }
        assert forall|q: int| #![trigger pref(w, ix, ig, q)] 0 <= q < npart(w, ix) implies part_wf(&b, w, pref(w, ix, ig, q), ig.pg) by {}
        assert forall|q: int, c: u32|
            #![trigger in_seg(w, pref(w, ix, ig, q), c)]
            0 <= q < npart(w, ix) && in_seg(w, pref(w, ix, ig, q), c) implies !in_table(w, ix.d, c) && c != ix.root && forall|jj: int|
                0 <= jj < nrec(w, ix, ig) ==> #[trigger] recblk(w, ix, jj) != c by {
            assert(q < n);
            assert(in_seg(w0, pref(w0, ix, ig, q), c));
            assert forall|jj: int| 0 <= jj < nrec(w, ix, ig) implies #[trigger] recblk(w, ix, jj) != c by {
                if jj < nrec(w0, ix, ig) {
                    assert(recblk(w, ix, jj) == recblk(w0, ix, jj));
                }
            }
        }
        assert forall|q1: int, q2: int, c: u32|
            #![trigger in_seg(w, pref(w, ix, ig, q1), c), in_seg(w, pref(w, ix, ig, q2), c)]
            0 <= q1 < npart(w, ix) && 0 <= q2 < npart(w, ix) && q1 != q2 && in_seg(w, pref(w, ix, ig, q1), c) implies !in_seg(w, pref(w, ix, ig, q2), c) by {
            assert(q1 < n);
            if q2 < n {
                assert(in_seg(w0, pref(w0, ix, ig, q1), c));
            }
        }
    }
    assert(table_to_rows(w, ix, ig)) by {
        reveal(table_to_rows);
        assert forall|key: Key|
            #![trigger tget(w, ix.d, key)]
            tget(w, ix.d, key) is Some && tget(w, ix.d, key)->0.part != DELETED implies {
                let v = tget(w, ix.d, key)->0;
                &&& (v.part as int) < npart(w, ix)
                &&& (v.slot as int) < prows(w, pref(w, ix, ig, v.part as int), ig.pg).len()
                &&& prows(w, pref(w, ix, ig, v.part as int), ig.pg)[v.slot as int].key == key
                &&& !prows(w, pref(w, ix, ig, v.part as int), ig.pg)[v.slot as int].dead
            } by {
            assert(tget(w0, ix.d, key) == tget(w, ix.d, key));
        }
    }
    assert(rows_to_table(w, ix, ig)) by {
        reveal(rows_to_table);
        assert forall|q: int, t: int|
            #![trigger prows(w, pref(w, ix, ig, q), ig.pg)[t]]
            0 <= q < npart(w, ix) && 0 <= t < prows(w, pref(w, ix, ig, q), ig.pg).len() && !prows(w, pref(w, ix, ig, q), ig.pg)[t].dead implies {
                let key = prows(w, pref(w, ix, ig, q), ig.pg)[t].key;
                &&& tget(w, ix.d, key) is Some
                &&& tget(w, ix.d, key)->0.part == q
                &&& tget(w, ix.d, key)->0.slot == t
            } by {
            assert(q < n);
            assert(prows(w0, pref(w0, ix, ig, q), ig.pg)[t] == prows(w, pref(w, ix, ig, q), ig.pg)[t]);
        }
    }
    assert forall|key: Key| #[trigger] iview(w, ix, ig, key) == iview(w0, ix, ig, key) by {
        reveal(table_to_rows);
        if tget(w0, ix.d, key) is Some && tget(w0, ix.d, key)->0.part != DELETED {
            let q = tget(w0, ix.d, key)->0.part as int;
            assert(pref(w, ix, ig, q) == pref(w0, ix, ig, q));
        }
    }
}

/// The allocator's frame keeps the whole index.
#[verifier::spinoff_prover]
#[verifier::rlimit(100)]
pub proof fn lemma_index_alloc_keeps(b0: Blocks, w0: Seq<u32>, b1: Blocks, w1: Seq<u32>, ix: Ix, ig: IGeom)
    requires
        index_wf(&b0, w0, ix, ig),
        b1.wf(w1),
        b0.unchanged_owned(w0, w1),
        b1.high_water >= b0.high_water,
        forall|c: u32| b0.owned(c) ==> #[trigger] b1.owned(c),
    ensures
        index_wf(&b1, w1, ix, ig),
        forall|key: Key| #[trigger] iview(w1, ix, ig, key) == iview(w0, ix, ig, key),
        npart(w1, ix) == npart(w0, ix),
        forall|c: u32| #![trigger bw(w1, c)] b0.owned(c) ==> bw(w1, c) == bw(w0, c),
{
    crate::subject_table::lemma_base_monotone_le(b0.high_water, b1.high_water);
    assert forall|c: u32| #![trigger bw(w1, c)] b0.owned(c) implies bw(w1, c) == bw(w0, c) by {
        crate::bucket::lemma_bw_unchanged(b0, w0, w1, c);
    }
    assert forall|c: u32| #![trigger in_table(w0, ix.d, c)] in_table(w0, ix.d, c) implies b1.owned(c) && bw(w1, c) == bw(w0, c) by {
        if c != ix.d {
            let x = choose|x: int|
                0 <= x < crate::subject_table::nslots(crate::subject_table::depth(w0, ix.d)) && #[trigger] crate::subject_table::dir_at(w0, ix.d, x) == c;
        }
    }
    crate::subject_table::lemma_table_transfer(b0, w0, b1, w1, ix.d);
    assert(crate::subject_table::outside_kept(b0, w0, b1, w1, ix.d)) by {
        reveal(crate::subject_table::outside_kept);
    }
    lemma_table_op_keeps(b0, w0, b1, w1, ix, ig);
    lemma_same_bij(w0, w1, ix, ig);
}

/// After an upsert of `key` (a new live row at `(p, sn)`, its old row if any marked dead, and the
/// table pointing at the new row) the correspondence holds, `key` shows the new payload, and every
/// other subject is unchanged.
#[verifier::spinoff_prover]
#[verifier::rlimit(150)]
pub proof fn lemma_upsert_bij(w0: Seq<u32>, w3: Seq<u32>, ix: Ix, ig: IGeom, key: Key, stamp: u64, p: int, payload: Seq<u32>)
    requires
        table_to_rows(w0, ix, ig),
        rows_to_table(w0, ix, ig),
        npart(w0, ix) < DELETED,
        0 <= p < npart(w0, ix),
        npart(w3, ix) == npart(w0, ix),
        forall|q: int| 0 <= q < npart(w0, ix) ==> #[trigger] pref(w3, ix, ig, q) == pref(w0, ix, ig, q),
        forall|q: int|
            #![trigger pref(w0, ix, ig, q)]
            0 <= q < npart(w0, ix) ==> prows(w3, pref(w0, ix, ig, q), ig.pg).len() == prows(w0, pref(w0, ix, ig, q), ig.pg).len()
                + if q == p { 1int } else { 0int },
        forall|q: int, t: int|
            0 <= q < npart(w0, ix) && 0 <= t < prows(w0, pref(w0, ix, ig, q), ig.pg).len() ==> #[trigger] prows(
                w3,
                pref(w0, ix, ig, q),
                ig.pg,
            )[t] == if tget(w0, ix.d, key) is Some && tget(w0, ix.d, key)->0.part != DELETED && q == tget(w0, ix.d, key)->0.part
                && t == tget(w0, ix.d, key)->0.slot {
                crate::rows::Row { dead: true, ..prows(w0, pref(w0, ix, ig, q), ig.pg)[t] }
            } else {
                prows(w0, pref(w0, ix, ig, q), ig.pg)[t]
            },
        prows(w3, pref(w0, ix, ig, p), ig.pg)[prows(w0, pref(w0, ix, ig, p), ig.pg).len() as int] == (crate::rows::Row {
            key,
            dead: false,
            payload,
        }),
        tget(w3, ix.d, key) == Some(Val { stamp, part: p as u32, slot: prows(w0, pref(w0, ix, ig, p), ig.pg).len() as u32 }),
        prows(w0, pref(w0, ix, ig, p), ig.pg).len() < u32::MAX,
        forall|k2: Key| k2 != key ==> #[trigger] tget(w3, ix.d, k2) == tget(w0, ix.d, k2),
    ensures
        table_to_rows(w3, ix, ig),
        rows_to_table(w3, ix, ig),
        forall|k2: Key| k2 != key ==> #[trigger] iview(w3, ix, ig, k2) == iview(w0, ix, ig, k2),
        iview(w3, ix, ig, key) == Some((stamp, Some(payload))),
{
    reveal(table_to_rows);
    reveal(rows_to_table);
    let had = tget(w0, ix.d, key) is Some && tget(w0, ix.d, key)->0.part != DELETED;
    let sn = prows(w0, pref(w0, ix, ig, p), ig.pg).len() as int;
    assert(pref(w3, ix, ig, p) == pref(w0, ix, ig, p));
    assert(prows(w3, pref(w0, ix, ig, p), ig.pg).len() == sn + 1);
    assert forall|k: Key|
        #![trigger tget(w3, ix.d, k)]
        tget(w3, ix.d, k) is Some && tget(w3, ix.d, k)->0.part != DELETED implies {
            let v = tget(w3, ix.d, k)->0;
            &&& (v.part as int) < npart(w3, ix)
            &&& (v.slot as int) < prows(w3, pref(w3, ix, ig, v.part as int), ig.pg).len()
            &&& prows(w3, pref(w3, ix, ig, v.part as int), ig.pg)[v.slot as int].key == k
            &&& !prows(w3, pref(w3, ix, ig, v.part as int), ig.pg)[v.slot as int].dead
        } by {
        if k != key {
            let v = tget(w0, ix.d, k)->0;
            assert(tget(w0, ix.d, k) is Some);
            let q = v.part as int;
            assert(pref(w3, ix, ig, q) == pref(w0, ix, ig, q));
            assert(prows(w3, pref(w0, ix, ig, q), ig.pg)[v.slot as int] == prows(w0, pref(w0, ix, ig, q), ig.pg)[v.slot as int]) by {
                if had && q == tget(w0, ix.d, key)->0.part && v.slot == tget(w0, ix.d, key)->0.slot {
                    assert(tget(w0, ix.d, key) is Some);
                }
            }
        }
    }
    assert forall|q: int, t: int|
        #![trigger prows(w3, pref(w3, ix, ig, q), ig.pg)[t]]
        0 <= q < npart(w3, ix) && 0 <= t < prows(w3, pref(w3, ix, ig, q), ig.pg).len() && !prows(w3, pref(w3, ix, ig, q), ig.pg)[t].dead implies {
            let k = prows(w3, pref(w3, ix, ig, q), ig.pg)[t].key;
            &&& tget(w3, ix.d, k) is Some
            &&& tget(w3, ix.d, k)->0.part == q
            &&& tget(w3, ix.d, k)->0.slot == t
        } by {
        assert(pref(w3, ix, ig, q) == pref(w0, ix, ig, q));
        if !(q == p && t == sn) {
            assert(t < prows(w0, pref(w0, ix, ig, q), ig.pg).len());
            let r0 = prows(w0, pref(w0, ix, ig, q), ig.pg)[t];
            assert(!r0.dead);
            let k = r0.key;
            assert(tget(w0, ix.d, k) is Some && tget(w0, ix.d, k)->0.part == q && tget(w0, ix.d, k)->0.slot == t);
            if k == key {
                assert(had);
            }
        }
    }
    assert forall|k2: Key| k2 != key implies #[trigger] iview(w3, ix, ig, k2) == iview(w0, ix, ig, k2) by {
        if tget(w0, ix.d, k2) is Some && tget(w0, ix.d, k2)->0.part != DELETED {
            let v = tget(w0, ix.d, k2)->0;
            assert(pref(w3, ix, ig, v.part as int) == pref(w0, ix, ig, v.part as int));
            assert(prows(w3, pref(w0, ix, ig, v.part as int), ig.pg)[v.slot as int].payload == prows(w0, pref(w0, ix, ig, v.part as int), ig.pg)[v.slot as int].payload);
        }
    }
    assert((p as u32) as int == p);
    assert((sn as u32) as int == sn);
}

/// Same map; the partitions gained only a dead row at the end of `p`. The correspondence holds and
/// every view is unchanged.
#[verifier::spinoff_prover]
pub proof fn lemma_dead_row_bij(w0: Seq<u32>, w3: Seq<u32>, ix: Ix, ig: IGeom, p: int)
    requires
        table_to_rows(w0, ix, ig),
        rows_to_table(w0, ix, ig),
        0 <= p < npart(w0, ix),
        npart(w3, ix) == npart(w0, ix),
        forall|q: int| 0 <= q < npart(w0, ix) ==> #[trigger] pref(w3, ix, ig, q) == pref(w0, ix, ig, q),
        forall|q: int|
            #![trigger pref(w0, ix, ig, q)]
            0 <= q < npart(w0, ix) ==> prows(w3, pref(w0, ix, ig, q), ig.pg).len() == prows(w0, pref(w0, ix, ig, q), ig.pg).len()
                + if q == p { 1int } else { 0int },
        forall|q: int, t: int|
            0 <= q < npart(w0, ix) && 0 <= t < prows(w0, pref(w0, ix, ig, q), ig.pg).len() ==> #[trigger] prows(
                w3,
                pref(w0, ix, ig, q),
                ig.pg,
            )[t] == prows(w0, pref(w0, ix, ig, q), ig.pg)[t],
        prows(w3, pref(w0, ix, ig, p), ig.pg)[prows(w0, pref(w0, ix, ig, p), ig.pg).len() as int].dead,
        forall|k: Key| #[trigger] tget(w3, ix.d, k) == tget(w0, ix.d, k),
    ensures
        table_to_rows(w3, ix, ig),
        rows_to_table(w3, ix, ig),
        forall|k: Key| #[trigger] iview(w3, ix, ig, k) == iview(w0, ix, ig, k),
{
    reveal(table_to_rows);
    reveal(rows_to_table);
    let sn = prows(w0, pref(w0, ix, ig, p), ig.pg).len() as int;
    assert forall|k: Key|
        #![trigger tget(w3, ix.d, k)]
        tget(w3, ix.d, k) is Some && tget(w3, ix.d, k)->0.part != DELETED implies {
            let v = tget(w3, ix.d, k)->0;
            &&& (v.part as int) < npart(w3, ix)
            &&& (v.slot as int) < prows(w3, pref(w3, ix, ig, v.part as int), ig.pg).len()
            &&& prows(w3, pref(w3, ix, ig, v.part as int), ig.pg)[v.slot as int].key == k
            &&& !prows(w3, pref(w3, ix, ig, v.part as int), ig.pg)[v.slot as int].dead
        } by {
        let v = tget(w0, ix.d, k)->0;
        assert(tget(w0, ix.d, k) is Some);
        assert(pref(w3, ix, ig, v.part as int) == pref(w0, ix, ig, v.part as int));
        assert(prows(w3, pref(w0, ix, ig, v.part as int), ig.pg)[v.slot as int] == prows(w0, pref(w0, ix, ig, v.part as int), ig.pg)[v.slot as int]);
    }
    assert forall|q: int, t: int|
        #![trigger prows(w3, pref(w3, ix, ig, q), ig.pg)[t]]
        0 <= q < npart(w3, ix) && 0 <= t < prows(w3, pref(w3, ix, ig, q), ig.pg).len() && !prows(w3, pref(w3, ix, ig, q), ig.pg)[t].dead implies {
            let k = prows(w3, pref(w3, ix, ig, q), ig.pg)[t].key;
            &&& tget(w3, ix.d, k) is Some
            &&& tget(w3, ix.d, k)->0.part == q
            &&& tget(w3, ix.d, k)->0.slot == t
        } by {
        assert(pref(w3, ix, ig, q) == pref(w0, ix, ig, q));
        assert(!(q == p && t == sn));
        assert(prows(w0, pref(w0, ix, ig, q), ig.pg)[t] == prows(w3, pref(w3, ix, ig, q), ig.pg)[t]);
    }
    assert forall|k: Key| #[trigger] iview(w3, ix, ig, k) == iview(w0, ix, ig, k) by {
        if tget(w0, ix.d, k) is Some && tget(w0, ix.d, k)->0.part != DELETED {
            let v = tget(w0, ix.d, k)->0;
            assert(pref(w3, ix, ig, v.part as int) == pref(w0, ix, ig, v.part as int));
            assert(prows(w3, pref(w0, ix, ig, v.part as int), ig.pg)[v.slot as int] == prows(w0, pref(w0, ix, ig, v.part as int), ig.pg)[v.slot as int]);
        }
    }
}

/// Block `c` belongs to the index: the table, the root, a record block in use, or a segment.
pub open spec fn in_index(w: Seq<u32>, ix: Ix, ig: IGeom, c: u32) -> bool {
    ||| in_table(w, ix.d, c)
    ||| c == ix.root
    ||| exists|j: int| 0 <= j < nrec(w, ix, ig) && #[trigger] recblk(w, ix, j) == c
    ||| exists|p: int| 0 <= p < npart(w, ix) && #[trigger] in_seg(w, pref(w, ix, ig, p), c)
}

/// An index whose blocks are all still owned and unchanged is the same index.
#[verifier::spinoff_prover]
#[verifier::rlimit(100)]
pub proof fn lemma_index_transfer(b0: Blocks, w0: Seq<u32>, b1: Blocks, w1: Seq<u32>, ix: Ix, ig: IGeom)
    requires
        index_wf(&b0, w0, ix, ig),
        b1.wf(w1),
        forall|c: u32| #![trigger in_index(w0, ix, ig, c)] in_index(w0, ix, ig, c) ==> b1.owned(c) && bw(w1, c) == bw(w0, c),
    ensures
        index_wf(&b1, w1, ix, ig),
        forall|k: Key| #[trigger] iview(w1, ix, ig, k) == iview(w0, ix, ig, k),
        forall|c: u32| #[trigger] in_index(w1, ix, ig, c) == in_index(w0, ix, ig, c),
        npart(w1, ix) == npart(w0, ix),
        forall|q: int|
            #![trigger pref(w1, ix, ig, q)]
            0 <= q < npart(w0, ix) ==> pref(w1, ix, ig, q) == pref(w0, ix, ig, q) && prows(w1, pref(w1, ix, ig, q), ig.pg) == prows(
                w0,
                pref(w0, ix, ig, q),
                ig.pg,
            ),
{
    reveal(layout_ok);
    let k = ig.k as int;
    assert(in_index(w0, ix, ig, ix.root));
    assert(bw(w1, ix.root) == bw(w0, ix.root));
    assert forall|c: u32| #![trigger in_table(w0, ix.d, c)] in_table(w0, ix.d, c) implies b1.owned(c) && bw(w1, c) == bw(w0, c) by {
        assert(in_index(w0, ix, ig, c));
    }
    crate::subject_table::lemma_table_transfer(b0, w0, b1, w1, ix.d);
    assert forall|q: int|
        #![trigger pref(w1, ix, ig, q)]
        0 <= q < npart(w0, ix) implies pref(w1, ix, ig, q) == pref(w0, ix, ig, q) && part_wf(&b1, w1, pref(w1, ix, ig, q), ig.pg)
            && prows(w1, pref(w1, ix, ig, q), ig.pg) == prows(w0, pref(w0, ix, ig, q), ig.pg) && forall|c: u32| #[trigger] in_seg(
            w1,
            pref(w1, ix, ig, q),
            c,
        ) == in_seg(w0, pref(w0, ix, ig, q), c) by {
        let qr = pref(w0, ix, ig, q);
        assert(pref(w1, ix, ig, q) == qr);
        lemma_rec_in_use(q, npart(w0, ix), k);
        assert(recblk(w0, ix, q / k) == qr.rb);
        assert(in_index(w0, ix, ig, qr.rb));
        assert(bw(w1, qr.rb) == bw(w0, qr.rb));
        assert forall|c: u32| #![trigger in_seg(w0, qr, c)] in_seg(w0, qr, c) implies b1.owned(c) && bw(w1, c) == bw(w0, c) by {
            assert(in_index(w0, ix, ig, c));
        }
        crate::partition::lemma_part_transfer(b0, w0, b1, w1, qr, ig.pg);
    }
    assert forall|j: int| 0 <= j < nrec(w0, ix, ig) implies #[trigger] recblk(w1, ix, j) == recblk(w0, ix, j) by {}
    assert(layout_ok(&b1, w1, ix, ig)) by {
        assert forall|j: int| #![trigger recblk(w1, ix, j)] 0 <= j < nrec(w1, ix, ig) implies b1.owned(recblk(w1, ix, j)) && recblk(w1, ix, j) != ix.root
            && !in_table(w1, ix.d, recblk(w1, ix, j)) by {
            assert(in_index(w0, ix, ig, recblk(w0, ix, j)));
        }
        assert forall|i: int, j: int| #![trigger recblk(w1, ix, i), recblk(w1, ix, j)] 0 <= i < j < nrec(w1, ix, ig) implies recblk(w1, ix, i) != recblk(w1, ix, j) by {}
        assert forall|q: int| #![trigger pref(w1, ix, ig, q)] 0 <= q < npart(w1, ix) implies part_wf(&b1, w1, pref(w1, ix, ig, q), ig.pg) by {}
        assert forall|q: int, c: u32|
            #![trigger in_seg(w1, pref(w1, ix, ig, q), c)]
            0 <= q < npart(w1, ix) && in_seg(w1, pref(w1, ix, ig, q), c) implies !in_table(w1, ix.d, c) && c != ix.root && forall|j: int|
                0 <= j < nrec(w1, ix, ig) ==> #[trigger] recblk(w1, ix, j) != c by {
            assert(in_seg(w0, pref(w0, ix, ig, q), c));
        }
        assert forall|q1: int, q2: int, c: u32|
            #![trigger in_seg(w1, pref(w1, ix, ig, q1), c), in_seg(w1, pref(w1, ix, ig, q2), c)]
            0 <= q1 < npart(w1, ix) && 0 <= q2 < npart(w1, ix) && q1 != q2 && in_seg(w1, pref(w1, ix, ig, q1), c) implies !in_seg(w1, pref(w1, ix, ig, q2), c) by {
            assert(in_seg(w0, pref(w0, ix, ig, q1), c));
        }
    }
    lemma_same_bij(w0, w1, ix, ig);
    assert forall|c: u32| #[trigger] in_index(w1, ix, ig, c) == in_index(w0, ix, ig, c) by {
        if in_index(w0, ix, ig, c) && !in_table(w0, ix.d, c) && c != ix.root {
            if exists|j: int| 0 <= j < nrec(w0, ix, ig) && #[trigger] recblk(w0, ix, j) == c {
                let j = choose|j: int| 0 <= j < nrec(w0, ix, ig) && #[trigger] recblk(w0, ix, j) == c;
                assert(recblk(w1, ix, j) == c);
            } else {
                let q = choose|q: int| 0 <= q < npart(w0, ix) && #[trigger] in_seg(w0, pref(w0, ix, ig, q), c);
                assert(in_seg(w1, pref(w1, ix, ig, q), c));
            }
        }
        if in_index(w1, ix, ig, c) && !in_table(w1, ix.d, c) && c != ix.root {
            if exists|j: int| 0 <= j < nrec(w1, ix, ig) && #[trigger] recblk(w1, ix, j) == c {
                let j = choose|j: int| 0 <= j < nrec(w1, ix, ig) && #[trigger] recblk(w1, ix, j) == c;
                assert(recblk(w0, ix, j) == c);
            } else {
                let q = choose|q: int| 0 <= q < npart(w1, ix) && #[trigger] in_seg(w1, pref(w1, ix, ig, q), c);
                assert(in_seg(w0, pref(w0, ix, ig, q), c));
            }
        }
    }
}

/// Emptying a partition whose rows are all dead keeps the correspondence and every view.
#[verifier::spinoff_prover]
pub proof fn lemma_clear_bij(w0: Seq<u32>, w1: Seq<u32>, ix: Ix, ig: IGeom, p: int)
    requires
        table_to_rows(w0, ix, ig),
        rows_to_table(w0, ix, ig),
        0 <= p < npart(w0, ix),
        forall|s: int| 0 <= s < prows(w0, pref(w0, ix, ig, p), ig.pg).len() ==> #[trigger] prows(w0, pref(w0, ix, ig, p), ig.pg)[s].dead,
        npart(w1, ix) == npart(w0, ix),
        forall|q: int| 0 <= q < npart(w0, ix) ==> #[trigger] pref(w1, ix, ig, q) == pref(w0, ix, ig, q),
        forall|q: int|
            #![trigger pref(w1, ix, ig, q)]
            0 <= q < npart(w0, ix) && q != p ==> prows(w1, pref(w1, ix, ig, q), ig.pg) == prows(w0, pref(w0, ix, ig, q), ig.pg),
        prows(w1, pref(w0, ix, ig, p), ig.pg).len() == 0,
        forall|k: Key| #[trigger] tget(w1, ix.d, k) == tget(w0, ix.d, k),
    ensures
        table_to_rows(w1, ix, ig),
        rows_to_table(w1, ix, ig),
        forall|k: Key| #[trigger] iview(w1, ix, ig, k) == iview(w0, ix, ig, k),
{
    reveal(table_to_rows);
    reveal(rows_to_table);
    assert forall|k: Key|
        #![trigger tget(w1, ix.d, k)]
        tget(w1, ix.d, k) is Some && tget(w1, ix.d, k)->0.part != DELETED implies {
            let v = tget(w1, ix.d, k)->0;
            &&& (v.part as int) < npart(w1, ix)
            &&& (v.slot as int) < prows(w1, pref(w1, ix, ig, v.part as int), ig.pg).len()
            &&& prows(w1, pref(w1, ix, ig, v.part as int), ig.pg)[v.slot as int].key == k
            &&& !prows(w1, pref(w1, ix, ig, v.part as int), ig.pg)[v.slot as int].dead
        } by {
        let v = tget(w0, ix.d, k)->0;
        assert(tget(w0, ix.d, k) is Some);
        assert(v.part as int != p);
        assert(pref(w1, ix, ig, v.part as int) == pref(w0, ix, ig, v.part as int));
    }
    assert forall|q: int, t: int|
        #![trigger prows(w1, pref(w1, ix, ig, q), ig.pg)[t]]
        0 <= q < npart(w1, ix) && 0 <= t < prows(w1, pref(w1, ix, ig, q), ig.pg).len() && !prows(w1, pref(w1, ix, ig, q), ig.pg)[t].dead implies {
            let k = prows(w1, pref(w1, ix, ig, q), ig.pg)[t].key;
            &&& tget(w1, ix.d, k) is Some
            &&& tget(w1, ix.d, k)->0.part == q
            &&& tget(w1, ix.d, k)->0.slot == t
        } by {
        assert(pref(w1, ix, ig, q) == pref(w0, ix, ig, q));
        assert(q != p);
        assert(prows(w0, pref(w0, ix, ig, q), ig.pg)[t] == prows(w1, pref(w1, ix, ig, q), ig.pg)[t]);
    }
    assert forall|k: Key| #[trigger] iview(w1, ix, ig, k) == iview(w0, ix, ig, k) by {
        if tget(w0, ix.d, k) is Some && tget(w0, ix.d, k)->0.part != DELETED {
            let v = tget(w0, ix.d, k)->0;
            assert(v.part as int != p);
            assert(pref(w1, ix, ig, v.part as int) == pref(w0, ix, ig, v.part as int));
        }
    }
}

/// Partition `p`'s centroid words.
pub open spec fn centroid(w: Seq<u32>, ix: Ix, ig: IGeom, p: int) -> Seq<u32> {
    let pr = pref(w, ix, ig, p);
    bw(w, pr.rb).subrange(pr.ro + 3 + ig.pg.maxb, pr.ro + rw(ig))
}

/// Writing only partition `p`'s centroid words keeps the index and every view.
#[verifier::spinoff_prover]
#[verifier::rlimit(150)]
pub proof fn lemma_centroid_write(b: Blocks, w0: Seq<u32>, w1: Seq<u32>, ix: Ix, ig: IGeom, p: int)
    requires
        index_wf(&b, w0, ix, ig),
        0 <= p < npart(w0, ix),
        b.wf(w1),
        forall|c: u32| #![trigger bw(w1, c)] c != pref(w0, ix, ig, p).rb && b.owned(c) ==> bw(w1, c) == bw(w0, c),
        forall|x: int|
            0 <= x < BLOCK_WORDS && !(pref(w0, ix, ig, p).ro + 3 + ig.pg.maxb <= x < pref(w0, ix, ig, p).ro + rw(ig)) ==> #[trigger] bw(
                w1,
                pref(w0, ix, ig, p).rb,
            )[x] == bw(w0, pref(w0, ix, ig, p).rb)[x],
    ensures
        index_wf(&b, w1, ix, ig),
        forall|k: Key| #[trigger] iview(w1, ix, ig, k) == iview(w0, ix, ig, k),
        npart(w1, ix) == npart(w0, ix),
        forall|q: int| 0 <= q < npart(w0, ix) ==> #[trigger] pref(w1, ix, ig, q) == pref(w0, ix, ig, q),
        forall|q: int| 0 <= q < npart(w0, ix) && q != p ==> #[trigger] centroid(w1, ix, ig, q) == centroid(w0, ix, ig, q),
{
    reveal(layout_ok);
    let k = ig.k as int;
    let pr = pref(w0, ix, ig, p);
    lemma_rec_in_use(p, npart(w0, ix), k);
    lemma_record_range(ig, p, p);
    assert(recblk(w0, ix, p / k) == pr.rb);
    assert(pr.ro as int == (p % k) * rw(ig));
    assert(ix.root != pr.rb);
    assert(bw(w1, ix.root) == bw(w0, ix.root));
    assert forall|q: int| 0 <= q < npart(w0, ix) implies #[trigger] pref(w1, ix, ig, q) == pref(w0, ix, ig, q) by {}
    // Table blocks are not the record block.
    assert forall|c: u32| #![trigger in_table(w0, ix.d, c)] in_table(w0, ix.d, c) implies b.owned(c) && bw(w1, c) == bw(w0, c) by {
        if c != ix.d {
            let x = choose|x: int|
                0 <= x < crate::subject_table::nslots(crate::subject_table::depth(w0, ix.d)) && #[trigger] crate::subject_table::dir_at(w0, ix.d, x) == c;
        }
        assert(c != pr.rb);
    }
    crate::subject_table::lemma_table_transfer(b, w0, b, w1, ix.d);
    // Every partition keeps its record words and segments; other partitions keep their centroids.
    assert forall|q: int|
        #![trigger pref(w1, ix, ig, q)]
        0 <= q < npart(w0, ix) implies part_wf(&b, w1, pref(w1, ix, ig, q), ig.pg) && prows(w1, pref(w1, ix, ig, q), ig.pg) == prows(w0, pref(w0, ix, ig, q), ig.pg)
            && (forall|c: u32| #[trigger] in_seg(w1, pref(w1, ix, ig, q), c) == in_seg(w0, pref(w0, ix, ig, q), c))
            && (q != p ==> centroid(w1, ix, ig, q) == centroid(w0, ix, ig, q)) by {
        let qr = pref(w0, ix, ig, q);
        lemma_rec_in_use(q, npart(w0, ix), k);
        lemma_record_range(ig, q, p);
        lemma_record_range(ig, q, q);
        assert(recblk(w0, ix, q / k) == qr.rb);
        assert(qr.ro as int == (q % k) * rw(ig));
        assert(part_wf(&b, w0, qr, ig.pg));
        if qr.rb == pr.rb && q != p {
            assert(q / k == p / k) by {
                if q / k < p / k {
                    assert(recblk(w0, ix, q / k) != recblk(w0, ix, p / k));
                } else if p / k < q / k {
                    assert(recblk(w0, ix, p / k) != recblk(w0, ix, q / k));
                }
            }
        }
        assert forall|x: int| qr.ro <= x < qr.ro + 3 + ig.pg.maxb implies #[trigger] bw(w1, qr.rb)[x] == bw(w0, qr.rb)[x] by {
            if qr.rb == pr.rb {
                assert(0 <= x < BLOCK_WORDS);
            }
        }
        assert forall|c: u32| #![trigger in_seg(w0, qr, c)] in_seg(w0, qr, c) implies b.owned(c) && bw(w1, c) == bw(w0, c) by {
            let ii = choose|ii: int| 0 <= ii < pnb(w0, qr) && #[trigger] pblk(w0, qr, ii) == c;
            assert(c != pr.rb);
        }
        crate::partition::lemma_part_transfer(b, w0, b, w1, qr, ig.pg);
        if q != p {
            assert(centroid(w1, ix, ig, q) =~= centroid(w0, ix, ig, q)) by {
                assert forall|x: int| 0 <= x < ig.cw implies #[trigger] centroid(w1, ix, ig, q)[x] == centroid(w0, ix, ig, q)[x] by {
                    let y = qr.ro + 3 + ig.pg.maxb + x;
                    assert(0 <= y < BLOCK_WORDS);
                    if qr.rb == pr.rb {
                        assert(!(pr.ro + 3 + ig.pg.maxb <= y < pr.ro + rw(ig)));
                    }
                }
            }
        }
    }
    assert forall|j: int| 0 <= j < nrec(w0, ix, ig) implies #[trigger] recblk(w1, ix, j) == recblk(w0, ix, j) by {}
    assert(layout_ok(&b, w1, ix, ig)) by {
        assert forall|j: int| #![trigger recblk(w1, ix, j)] 0 <= j < nrec(w1, ix, ig) implies b.owned(recblk(w1, ix, j)) && recblk(w1, ix, j) != ix.root
            && !in_table(w1, ix.d, recblk(w1, ix, j)) by {}
        assert forall|i1: int, i2: int| #![trigger recblk(w1, ix, i1), recblk(w1, ix, i2)] 0 <= i1 < i2 < nrec(w1, ix, ig) implies recblk(w1, ix, i1) != recblk(w1, ix, i2) by {}
        assert forall|q: int| #![trigger pref(w1, ix, ig, q)] 0 <= q < npart(w1, ix) implies part_wf(&b, w1, pref(w1, ix, ig, q), ig.pg) by {}
        assert forall|q: int, c: u32|
            #![trigger in_seg(w1, pref(w1, ix, ig, q), c)]
            0 <= q < npart(w1, ix) && in_seg(w1, pref(w1, ix, ig, q), c) implies !in_table(w1, ix.d, c) && c != ix.root && forall|j: int|
                0 <= j < nrec(w1, ix, ig) ==> #[trigger] recblk(w1, ix, j) != c by {
            assert(in_seg(w0, pref(w0, ix, ig, q), c));
        }
        assert forall|q1: int, q2: int, c: u32|
            #![trigger in_seg(w1, pref(w1, ix, ig, q1), c), in_seg(w1, pref(w1, ix, ig, q2), c)]
            0 <= q1 < npart(w1, ix) && 0 <= q2 < npart(w1, ix) && q1 != q2 && in_seg(w1, pref(w1, ix, ig, q1), c) implies !in_seg(w1, pref(w1, ix, ig, q2), c) by {
            assert(in_seg(w0, pref(w0, ix, ig, q1), c));
        }
    }
    lemma_same_bij(w0, w1, ix, ig);
}

/// Same map, same partitions: the correspondence carries over and every view is unchanged.
pub proof fn lemma_same_bij(w0: Seq<u32>, w2: Seq<u32>, ix: Ix, ig: IGeom)
    requires
        table_to_rows(w0, ix, ig),
        rows_to_table(w0, ix, ig),
        npart(w2, ix) == npart(w0, ix),
        forall|k: Key| #[trigger] tget(w2, ix.d, k) == tget(w0, ix.d, k),
        forall|p: int|
            #![trigger pref(w2, ix, ig, p)]
            0 <= p < npart(w0, ix) ==> pref(w2, ix, ig, p) == pref(w0, ix, ig, p) && prows(w2, pref(w2, ix, ig, p), ig.pg)
                == prows(w0, pref(w0, ix, ig, p), ig.pg),
    ensures
        table_to_rows(w2, ix, ig),
        rows_to_table(w2, ix, ig),
        forall|k: Key| #[trigger] iview(w2, ix, ig, k) == iview(w0, ix, ig, k),
{
    reveal(table_to_rows);
    reveal(rows_to_table);
    assert forall|k: Key|
        #![trigger tget(w2, ix.d, k)]
        tget(w2, ix.d, k) is Some && tget(w2, ix.d, k)->0.part != DELETED implies {
            let v = tget(w2, ix.d, k)->0;
            &&& (v.part as int) < npart(w2, ix)
            &&& (v.slot as int) < prows(w2, pref(w2, ix, ig, v.part as int), ig.pg).len()
            &&& prows(w2, pref(w2, ix, ig, v.part as int), ig.pg)[v.slot as int].key == k
            &&& !prows(w2, pref(w2, ix, ig, v.part as int), ig.pg)[v.slot as int].dead
        } by {
        assert(tget(w0, ix.d, k) is Some);
        assert(pref(w2, ix, ig, tget(w0, ix.d, k)->0.part as int) == pref(w0, ix, ig, tget(w0, ix.d, k)->0.part as int));
    }
    assert forall|p: int, s: int|
        #![trigger prows(w2, pref(w2, ix, ig, p), ig.pg)[s]]
        0 <= p < npart(w2, ix) && 0 <= s < prows(w2, pref(w2, ix, ig, p), ig.pg).len() && !prows(w2, pref(w2, ix, ig, p), ig.pg)[s].dead implies {
            let k = prows(w2, pref(w2, ix, ig, p), ig.pg)[s].key;
            &&& tget(w2, ix.d, k) is Some
            &&& tget(w2, ix.d, k)->0.part == p
            &&& tget(w2, ix.d, k)->0.slot == s
        } by {
        assert(pref(w2, ix, ig, p) == pref(w0, ix, ig, p));
        assert(prows(w0, pref(w0, ix, ig, p), ig.pg)[s] == prows(w2, pref(w2, ix, ig, p), ig.pg)[s]);
    }
    assert forall|k: Key| #[trigger] iview(w2, ix, ig, k) == iview(w0, ix, ig, k) by {
        if tget(w0, ix.d, k) is Some && tget(w0, ix.d, k)->0.part != DELETED {
            assert(pref(w2, ix, ig, tget(w0, ix.d, k)->0.part as int) == pref(w0, ix, ig, tget(w0, ix.d, k)->0.part as int));
        }
    }
}

/// After dropping a deleted entry for `key` the correspondence holds; `key` reads as absent and
/// every other subject's view is unchanged.
#[verifier::spinoff_prover]
pub proof fn lemma_gc_bij(w0: Seq<u32>, w1: Seq<u32>, ix: Ix, ig: IGeom, key: Key)
    requires
        table_to_rows(w0, ix, ig),
        rows_to_table(w0, ix, ig),
        npart(w1, ix) == npart(w0, ix),
        tget(w0, ix.d, key) is Some && tget(w0, ix.d, key)->0.part == DELETED,
        tget(w1, ix.d, key) is None,
        forall|k2: Key| k2 != key ==> #[trigger] tget(w1, ix.d, k2) == tget(w0, ix.d, k2),
        forall|p: int|
            #![trigger pref(w1, ix, ig, p)]
            0 <= p < npart(w0, ix) ==> pref(w1, ix, ig, p) == pref(w0, ix, ig, p) && prows(w1, pref(w1, ix, ig, p), ig.pg)
                == prows(w0, pref(w0, ix, ig, p), ig.pg),
    ensures
        table_to_rows(w1, ix, ig),
        rows_to_table(w1, ix, ig),
        iview(w1, ix, ig, key) is None,
        forall|k2: Key| k2 != key ==> #[trigger] iview(w1, ix, ig, k2) == iview(w0, ix, ig, k2),
{
    reveal(table_to_rows);
    reveal(rows_to_table);
    assert forall|k: Key|
        #![trigger tget(w1, ix.d, k)]
        tget(w1, ix.d, k) is Some && tget(w1, ix.d, k)->0.part != DELETED implies {
            let v = tget(w1, ix.d, k)->0;
            &&& (v.part as int) < npart(w1, ix)
            &&& (v.slot as int) < prows(w1, pref(w1, ix, ig, v.part as int), ig.pg).len()
            &&& prows(w1, pref(w1, ix, ig, v.part as int), ig.pg)[v.slot as int].key == k
            &&& !prows(w1, pref(w1, ix, ig, v.part as int), ig.pg)[v.slot as int].dead
        } by {
        assert(k != key);
        assert(tget(w0, ix.d, k) is Some);
        assert(pref(w1, ix, ig, tget(w0, ix.d, k)->0.part as int) == pref(w0, ix, ig, tget(w0, ix.d, k)->0.part as int));
    }
    assert forall|p: int, s: int|
        #![trigger prows(w1, pref(w1, ix, ig, p), ig.pg)[s]]
        0 <= p < npart(w1, ix) && 0 <= s < prows(w1, pref(w1, ix, ig, p), ig.pg).len() && !prows(w1, pref(w1, ix, ig, p), ig.pg)[s].dead implies {
            let k = prows(w1, pref(w1, ix, ig, p), ig.pg)[s].key;
            &&& tget(w1, ix.d, k) is Some
            &&& tget(w1, ix.d, k)->0.part == p
            &&& tget(w1, ix.d, k)->0.slot == s
        } by {
        assert(pref(w1, ix, ig, p) == pref(w0, ix, ig, p));
        assert(prows(w0, pref(w0, ix, ig, p), ig.pg)[s] == prows(w1, pref(w1, ix, ig, p), ig.pg)[s]);
        let k = prows(w0, pref(w0, ix, ig, p), ig.pg)[s].key;
        assert(tget(w0, ix.d, k) is Some && tget(w0, ix.d, k)->0.part == p);
        assert(k != key);
    }
    assert forall|k2: Key| k2 != key implies #[trigger] iview(w1, ix, ig, k2) == iview(w0, ix, ig, k2) by {
        if tget(w0, ix.d, k2) is Some && tget(w0, ix.d, k2)->0.part != DELETED {
            assert(pref(w1, ix, ig, tget(w0, ix.d, k2)->0.part as int) == pref(w0, ix, ig, tget(w0, ix.d, k2)->0.part as int));
        }
    }
}

/// What applying one delivery did.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Outcome {
    /// The delivery was the newest for its subject and is now recorded.
    Applied,
    /// Stale or duplicate; nothing changed.
    Ignored,
    /// Same stamp, different content; nothing changed (the stamp premise broke upstream).
    Conflict,
    /// The subject table could not grow; nothing changed in what the index holds.
    Full,
}

/// Operations on one vector index, each keeping [`index_wf`].
pub struct Index;

impl Index {
    /// Creates an empty index: a root block with no partitions and an empty subject table.
    #[verifier::spinoff_prover]
    #[verifier::rlimit(60)]
    #[expect(unused_variables, reason = "`ig` shapes the contract only.")]
    pub fn create<M: Mem>(blocks: &mut Blocks, m: &mut M, ig: IGeom) -> (r: Option<Ix>)
        requires
            old(blocks).wf(old(m).words()),
            igeom_wf(ig),
        ensures
            r is Some ==> index_wf(&*final(blocks), final(m).words(), r->0, ig),
            r is Some ==> forall|k: Key| #[trigger] iview(final(m).words(), r->0, ig, k) is None,
            r is Some ==> npart(final(m).words(), r->0) == 0,
            final(blocks).wf(final(m).words()),
    {
        let root = match blocks.alloc(m) {
            Some(b) => b,
            None => {
                return None;
            },
        };
        let ghost w1 = m.words();
        let ghost b1 = *blocks;
        let d = match SubjectTable::create(blocks, m) {
            Some(d) => d,
            None => {
                return None;
            },
        };
        let ghost w2 = m.words();
        proof {
            // The root was owned before the table existed, so it is outside the table.
            assert(b1.owned(root));
            assert(bw(w2, root) == bw(w1, root));
            assert(!in_table(w2, d, root));
        }
        BlockIo::write(blocks, m, root, 0, 0);
        let ix = Ix { d, root };
        proof {
            Self::lemma_created(*blocks, w2, m.words(), ix, ig);
        }
        Some(ix)
    }

    /// An empty table plus a zeroed root word make an empty, well-formed index.
    #[verifier::spinoff_prover]
    proof fn lemma_created(b: Blocks, w2: Seq<u32>, w: Seq<u32>, ix: Ix, ig: IGeom)
        requires
            igeom_wf(ig),
            table_wf(&b, w2, ix.d),
            forall|k: Key| #[trigger] tget(w2, ix.d, k) is None,
            b.owned(ix.root),
            !in_table(w2, ix.d, ix.root),
            b.wf(w),
            bw(w, ix.root) == bw(w2, ix.root).update(0, 0u32),
            forall|c: u32| #![trigger bw(w, c)] c != ix.root && b.owned(c) ==> bw(w, c) == bw(w2, c),
        ensures
            index_wf(&b, w, ix, ig),
            forall|k: Key| #[trigger] iview(w, ix, ig, k) is None,
            npart(w, ix) == 0,
    {
        assert(ix.root != ix.d) by {
            assert(in_table(w2, ix.d, ix.d));
        }
        assert forall|c: u32| #![trigger in_table(w2, ix.d, c)] in_table(w2, ix.d, c) implies b.owned(c) && bw(w, c) == bw(w2, c) by {
            if c != ix.d {
                let x = choose|x: int|
                    0 <= x < crate::subject_table::nslots(crate::subject_table::depth(w2, ix.d)) && #[trigger] crate::subject_table::dir_at(w2, ix.d, x) == c;
            }
        }
        crate::subject_table::lemma_table_transfer(b, w2, b, w, ix.d);
        assert(npart(w, ix) == 0);
        assert(nrec(w, ix, ig) == 0) by {
            vstd::arithmetic::div_mod::lemma_basic_div(ig.k as int - 1, ig.k as int);
        }
        assert(layout_ok(&b, w, ix, ig)) by {
            reveal(layout_ok);
        }
        assert(table_to_rows(w, ix, ig)) by {
            reveal(table_to_rows);
        }
        assert(rows_to_table(w, ix, ig)) by {
            reveal(rows_to_table);
        }
    }

    /// Adds an empty partition and returns its id. `None` (with the index unchanged) when the
    /// root is full or memory cannot grow.
    #[verifier::spinoff_prover]
    #[verifier::rlimit(100)]
    #[allow(clippy::manual_is_multiple_of, reason = "`is_multiple_of` has no specification in the pinned Verus release.")]
    pub fn add_partition<M: Mem>(blocks: &mut Blocks, m: &mut M, ix: Ix, ig: IGeom) -> (r: Option<u64>)
        requires
            index_wf(&*old(blocks), old(m).words(), ix, ig),
        ensures
            index_wf(&*final(blocks), final(m).words(), ix, ig),
            forall|key: Key| #[trigger] iview(final(m).words(), ix, ig, key) == iview(old(m).words(), ix, ig, key),
            r is Some ==> r->0 == npart(old(m).words(), ix) && npart(final(m).words(), ix) == npart(old(m).words(), ix) + 1
                && prows(final(m).words(), pref(final(m).words(), ix, ig, r->0 as int), ig.pg).len() == 0,
            r is None ==> npart(final(m).words(), ix) == npart(old(m).words(), ix),
    {
        let ghost w0 = m.words();
        let ghost b0 = *blocks;
        proof {
            reveal(layout_ok);
            assert(ig.k * (BLOCK_WORDS - 1) <= BLOCK_WORDS * BLOCK_WORDS) by (nonlinear_arith)
                requires
                    ig.k * rw(ig) <= BLOCK_WORDS,
                    rw(ig) >= 4,
            ;
            lemma_same_bij(w0, w0, ix, ig);
        }
        let n = u64::from(BlockIo::read(blocks, m, ix.root, 0));
        if n >= ig.k * (BLOCK_WORDS - 1) {
            return None;
        }
        let j = n / ig.k;
        proof {
            vstd::arithmetic::div_mod::lemma_fundamental_div_mod(n as int, ig.k as int);
            vstd::arithmetic::div_mod::lemma_mod_bound(n as int, ig.k as int);
            assert(j < BLOCK_WORDS - 1) by (nonlinear_arith)
                requires
                    n == ig.k * j + n % ig.k,
                    n < ig.k * (BLOCK_WORDS - 1),
                    ig.k >= 1,
            ;
            lemma_nrec_step(n as int, ig.k as int);
            lemma_record_range(ig, n as int, n as int);
        }
        let rb = if n % ig.k == 0 {
            if let Some(fresh) = blocks.alloc(m) {
                proof {
                    lemma_index_alloc_keeps(b0, w0, *blocks, m.words(), ix, ig);
                }
                fresh
            } else {
                proof {
                    lemma_index_alloc_keeps(b0, w0, *blocks, m.words(), ix, ig);
                }
                return None;
            }
        } else {
            BlockIo::read(blocks, m, ix.root, 1 + j)
        };
        let ghost w1 = m.words();
        let ghost b1 = *blocks;
        proof {
            reveal(layout_ok);
            if n % ig.k != 0 {
                assert(recblk(w0, ix, j as int) == rb);
            } else {
                // A fresh block is none of the index's blocks, which were all owned before.
                assert(!b0.owned(rb));
                assert(bw(w1, ix.root) == bw(w0, ix.root));
                assert forall|jj: int| 0 <= jj < j implies #[trigger] recblk(w1, ix, jj) != rb by {
                    assert(recblk(w0, ix, jj) == recblk(w1, ix, jj));
                }
                assert forall|p: int, c: u32| 0 <= p < npart(w1, ix) && #[trigger] in_seg(w1, pref(w1, ix, ig, p), c) implies c != rb by {
                    let pr0 = pref(w1, ix, ig, p);
                    let ii = choose|ii: int| 0 <= ii < pnb(w1, pr0) && #[trigger] pblk(w1, pr0, ii) == c;
                    assert(part_wf(&b1, w1, pr0, ig.pg));
                    assert(pref(w0, ix, ig, p) == pr0);
                    assert(part_wf(&b0, w0, pr0, ig.pg));
                    assert(bw(w1, pr0.rb) == bw(w0, pr0.rb)) by {
                        lemma_rec_in_use(p, npart(w0, ix), ig.k as int);
                    }
                    assert(pblk(w0, pr0, ii) == c);
                }
                assert(!in_table(w1, ix.d, rb)) by {
                    if in_table(w1, ix.d, rb) && rb != ix.d {
                        let x = choose|x: int|
                            0 <= x < crate::subject_table::nslots(crate::subject_table::depth(w1, ix.d)) && #[trigger] crate::subject_table::dir_at(w1, ix.d, x) == rb;
                        assert(crate::subject_table::slot_ok(&b1, w1, ix.d, rb));
                        assert(bw(w1, ix.d) == bw(w0, ix.d));
                        assert(crate::subject_table::dir_at(w0, ix.d, x) == rb);
                        assert(crate::subject_table::slot_ok(&b0, w0, ix.d, rb));
                    }
                    if rb == ix.d {
                        assert(b0.owned(ix.d));
                    }
                }
            }
        }
        let pr = PRef { rb, ro: (n % ig.k) * (3 + ig.pg.maxb + ig.cw) };
        Partition::init(blocks, m, pr, ig.pg);
        BlockIo::write(blocks, m, ix.root, 1 + j, rb);
        BlockIo::write(blocks, m, ix.root, 0, (n + 1) as u32);
        proof {
            lemma_partition_added(*blocks, w1, m.words(), ix, ig, pr);
        }
        Some(n)
    }

    /// Partition `p`'s record location.
    pub fn pref_of<M: Mem>(blocks: &Blocks, m: &M, ix: Ix, ig: IGeom, p: u64) -> (r: PRef)
        requires
            igeom_wf(ig),
            blocks.wf(m.words()),
            layout_ok(blocks, m.words(), ix, ig),
            p < npart(m.words(), ix),
        ensures
            r == pref(m.words(), ix, ig, p as int),
            part_wf(blocks, m.words(), r, ig.pg),
    {
        proof {
            reveal(layout_ok);
            vstd::arithmetic::div_mod::lemma_fundamental_div_mod(p as int, ig.k as int);
            vstd::arithmetic::div_mod::lemma_mod_bound(p as int, ig.k as int);
            assert((p as int / ig.k as int) < BLOCK_WORDS - 1) by (nonlinear_arith)
                requires
                    p as int == ig.k * (p as int / ig.k as int) + (p as int % ig.k as int),
                    0 <= (p as int % ig.k as int),
                    p < ig.k * (BLOCK_WORDS - 1),
                    ig.k >= 1,
            ;
            lemma_rec_in_use(p as int, npart(m.words(), ix), ig.k as int);
            lemma_record_range(ig, p as int, p as int);
            assert(pref(m.words(), ix, ig, p as int) == pref(m.words(), ix, ig, p as int));
        }
        let rb = BlockIo::read(blocks, m, ix.root, 1 + p / ig.k);
        let r = PRef { rb, ro: (p % ig.k) * (3 + ig.pg.maxb + ig.cw) };
        proof {
            reveal(layout_ok);
            assert(r == pref(m.words(), ix, ig, p as int));
            assert(part_wf(blocks, m.words(), pref(m.words(), ix, ig, p as int), ig.pg));
        }
        r
    }

    /// Drops `key`'s clock when it is a deletion stamped at or below `cutoff`. The caller passes
    /// a cutoff no later delivery for `key` can be at or below (see
    /// [`crate::clock::lemma_gc_deleted_unobservable`]); a live row or a newer clock stays.
    #[expect(unused_variables, reason = "`ig` shapes the contract only.")]
    pub fn collect<M: Mem>(blocks: &mut Blocks, m: &mut M, ix: Ix, ig: IGeom, key: Key, cutoff: u64) -> (r: bool)
        requires
            index_wf(&*old(blocks), old(m).words(), ix, ig),
        ensures
            index_wf(&*final(blocks), final(m).words(), ix, ig),
            forall|k2: Key| k2 != key ==> #[trigger] iview(final(m).words(), ix, ig, k2) == iview(old(m).words(), ix, ig, k2),
            r ==> iview(final(m).words(), ix, ig, key) is None && iview(old(m).words(), ix, ig, key) is Some
                && iview(old(m).words(), ix, ig, key).unwrap().1 is None && iview(old(m).words(), ix, ig, key).unwrap().0 <= cutoff,
            !r ==> iview(final(m).words(), ix, ig, key) == iview(old(m).words(), ix, ig, key),
    {
        let ghost w0 = m.words();
        match SubjectTable::get(blocks, m, ix.d, key) {
            Some((tb, l, j, v)) => {
                if v.part != DELETED || v.stamp > cutoff {
                    return false;
                }
                SubjectTable::remove(blocks, m, ix.d, key, tb, l, j);
                proof {
                    let w1 = m.words();
                    lemma_table_op_keeps(*blocks, w0, *blocks, w1, ix, ig);
                    lemma_gc_bij(w0, w1, ix, ig, key);
                }
                true
            },
            None => false,
        }
    }


    /// Applies a remove stamped `stamp` for `key`.
    #[verifier::spinoff_prover]
    #[verifier::rlimit(200)]
    pub fn apply_remove<M: Mem>(blocks: &mut Blocks, m: &mut M, ix: Ix, ig: IGeom, key: Key, stamp: u64) -> (r: Outcome)
        requires
            index_wf(&*old(blocks), old(m).words(), ix, ig),
        ensures
            index_wf(&*final(blocks), final(m).words(), ix, ig),
            forall|k2: Key| k2 != key ==> #[trigger] iview(final(m).words(), ix, ig, k2) == iview(old(m).words(), ix, ig, k2),
            r == Outcome::Applied ==> iview(final(m).words(), ix, ig, key) == Some((stamp, None::<Seq<u32>>))
                && (iview(old(m).words(), ix, ig, key) is None || stamp > iview(old(m).words(), ix, ig, key).unwrap().0),
            r != Outcome::Applied ==> iview(final(m).words(), ix, ig, key) == iview(old(m).words(), ix, ig, key),
            r == Outcome::Ignored ==> iview(old(m).words(), ix, ig, key) is Some && (stamp < iview(old(m).words(), ix, ig, key).unwrap().0
                || (stamp == iview(old(m).words(), ix, ig, key).unwrap().0 && iview(old(m).words(), ix, ig, key).unwrap().1 is None)),
            r == Outcome::Conflict ==> iview(old(m).words(), ix, ig, key) is Some && stamp == iview(old(m).words(), ix, ig, key).unwrap().0
                && iview(old(m).words(), ix, ig, key).unwrap().1 is Some,
            r == Outcome::Full ==> iview(old(m).words(), ix, ig, key) is None,
    {
        let ghost w0 = m.words();
        let ghost b0 = *blocks;
        let deleted = Val { stamp, part: DELETED, slot: 0 };
        if let Some((tb, l, j, v)) = SubjectTable::get(blocks, m, ix.d, key) {
            let cur = crate::clock::Clock { stamp: v.stamp, live: v.part != DELETED };
            match crate::clock::decide(Some(cur), stamp, v.part == DELETED) {
                crate::clock::Decision::Ignore => {
                    return Outcome::Ignored;
                },
                crate::clock::Decision::Conflict => {
                    return Outcome::Conflict;
                },
                crate::clock::Decision::Apply => {},
            }
            if v.part != DELETED {
                proof {
                    reveal(table_to_rows);
                    assert(tget(w0, ix.d, key) == Some(v));
                }
                let pr = Self::pref_of(blocks, m, ix, ig, u64::from(v.part));
                Partition::kill(blocks, m, pr, ig.pg, u64::from(v.slot));
                proof {
                    let w1 = m.words();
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
                    lemma_part_op_keeps(*blocks, w0, w1, ix, ig, v.part as int);
                    assert(bw(w1, ix.d) == bw(w0, ix.d)) by {
                        assert(in_table(w0, ix.d, ix.d));
                    }
                    assert(bw(w1, tb) == bw(w0, tb)) by {
                        crate::subject_table::lemma_slot_bound(crate::table_spec::spec_hash(key), crate::subject_table::depth(w0, ix.d));
                        let x = crate::subject_table::slot(crate::table_spec::spec_hash(key), crate::subject_table::depth(w0, ix.d)) as int;
                        assert(in_table(w0, ix.d, crate::subject_table::dir_at(w0, ix.d, x)));
                    }
                }
            }
            let ghost w1 = m.words();
            proof {
                // Facts about w1 relative to w0, in either case.
                assert(table_wf(&*blocks, w1, ix.d));
                assert(layout_ok(&*blocks, w1, ix, ig));
                assert(npart(w1, ix) == npart(w0, ix));
            }
            SubjectTable::set(blocks, m, ix.d, key, tb, l, j, deleted);
            proof {
                let w2 = m.words();
                lemma_table_op_keeps(*blocks, w1, *blocks, w2, ix, ig);
                assert forall|q: int| 0 <= q < npart(w0, ix) implies #[trigger] pref(w2, ix, ig, q) == pref(w0, ix, ig, q) by {
                    assert(pref(w1, ix, ig, q) == pref(w0, ix, ig, q));
                    assert(pref(w2, ix, ig, q) == pref(w1, ix, ig, q));
                }
                assert forall|q: int|
                    #![trigger pref(w0, ix, ig, q)]
                    0 <= q < npart(w0, ix) && (v.part == DELETED || q != v.part) implies prows(w2, pref(w0, ix, ig, q), ig.pg)
                        == prows(w0, pref(w0, ix, ig, q), ig.pg) by {
                    assert(pref(w1, ix, ig, q) == pref(w0, ix, ig, q));
                    assert(pref(w2, ix, ig, q) == pref(w1, ix, ig, q));
                }
                if v.part != DELETED {
                    let q = v.part as int;
                    assert(pref(w1, ix, ig, q) == pref(w0, ix, ig, q));
                    assert(pref(w2, ix, ig, q) == pref(w1, ix, ig, q));
                    assert(prows(w2, pref(w0, ix, ig, q), ig.pg) == prows(w1, pref(w0, ix, ig, q), ig.pg));
                }
                reveal(layout_ok);
                assert(npart(w0, ix) < DELETED) by {
                    assert(ig.k * (BLOCK_WORDS - 1) < DELETED) by (nonlinear_arith)
                        requires
                            ig.k * rw(ig) <= BLOCK_WORDS,
                            rw(ig) >= 4,
                    ;
                }
                lemma_remove_bij(w0, w2, ix, ig, key, stamp);
            }
            Outcome::Applied
        } else {
            let ok = SubjectTable::insert(blocks, m, ix.d, key, deleted);
            proof {
                let w2 = m.words();
                lemma_table_op_keeps(b0, w0, *blocks, w2, ix, ig);
                assert forall|q: int| 0 <= q < npart(w0, ix) implies #[trigger] pref(w2, ix, ig, q) == pref(w0, ix, ig, q) by {}
                assert forall|q: int|
                    #![trigger pref(w0, ix, ig, q)]
                    0 <= q < npart(w0, ix) implies prows(w2, pref(w0, ix, ig, q), ig.pg) == prows(w0, pref(w0, ix, ig, q), ig.pg) by {
                    assert(pref(w2, ix, ig, q) == pref(w0, ix, ig, q));
                }
                reveal(layout_ok);
                assert(npart(w0, ix) < DELETED) by {
                    assert(ig.k * (BLOCK_WORDS - 1) < DELETED) by (nonlinear_arith)
                        requires
                            ig.k * rw(ig) <= BLOCK_WORDS,
                            rw(ig) >= 4,
                    ;
                }
                if ok {
                    lemma_remove_bij(w0, w2, ix, ig, key, stamp);
                } else {
                    assert(tget(w2, ix.d, key) is None);
                    lemma_same_bij(w0, w2, ix, ig);
                }
            }
            if ok {
                Outcome::Applied
            } else {
                Outcome::Full
            }
        }
    }

    /// Records `key` at stamp `stamp` with `payload` in a new row of partition `p`: kills the
    /// key's old row, if any, and repoints the table. `cur` is what the table held for `key`.
    /// `Full` (with every view unchanged) when the partition or the table cannot grow.
    #[verifier::spinoff_prover]
    #[verifier::rlimit(400)]
    #[expect(clippy::too_many_arguments, reason = "each argument is a separate value the contract names")]
    fn place<M: Mem>(
        blocks: &mut Blocks,
        m: &mut M,
        ix: Ix,
        ig: IGeom,
        key: Key,
        stamp: u64,
        payload: &[u32],
        p: u64,
        cur: Option<(u32, u64, u64, Val)>,
    ) -> (r: Outcome)
        requires
            index_wf(&*old(blocks), old(m).words(), ix, ig),
            payload@.len() == ig.pg.seg.pw,
            p < npart(old(m).words(), ix),
            match cur {
                Some((b, l, j, v)) => b == crate::subject_table::bucket_of(old(m).words(), ix.d, key) && crate::table_spec::has(
                    bw(old(m).words(), b),
                    l as int,
                    j as int,
                ) && crate::bucket::line(bw(old(m).words(), b), l as int)[j as int].key == key && tget(old(m).words(), ix.d, key)
                    == Some(v),
                None => tget(old(m).words(), ix.d, key) is None,
            },
        ensures
            index_wf(&*final(blocks), final(m).words(), ix, ig),
            r == Outcome::Applied || r == Outcome::Full,
            forall|k2: Key| k2 != key ==> #[trigger] iview(final(m).words(), ix, ig, k2) == iview(old(m).words(), ix, ig, k2),
            r == Outcome::Applied ==> iview(final(m).words(), ix, ig, key) == Some((stamp, Some(payload@))),
            r == Outcome::Full ==> iview(final(m).words(), ix, ig, key) == iview(old(m).words(), ix, ig, key),
    {
        let ghost w0 = m.words();
        let ghost b0 = *blocks;
        proof {
            reveal(layout_ok);
            reveal(table_to_rows);
            assert(npart(w0, ix) < DELETED) by {
                assert(ig.k * (BLOCK_WORDS - 1) < DELETED) by (nonlinear_arith)
                    requires
                        ig.k * rw(ig) <= BLOCK_WORDS,
                        rw(ig) >= 4,
                ;
            }
        }
        let pr = Self::pref_of(blocks, m, ix, ig, p);
        let ghost rows0 = prows(w0, pr, ig.pg);
        proof {
            crate::partition::lemma_part_len_bound(*blocks, w0, pr, ig.pg);
        }
        let sn = if let Some(sn) = Partition::append(blocks, m, pr, ig.pg, key, payload) { sn } else {
            proof {
                let w1 = m.words();
                lemma_part_grow_keeps(b0, w0, *blocks, w1, ix, ig, p as int);
                assert forall|q: int|
                    #![trigger pref(w1, ix, ig, q)]
                    0 <= q < npart(w0, ix) implies pref(w1, ix, ig, q) == pref(w0, ix, ig, q) && prows(w1, pref(w1, ix, ig, q), ig.pg)
                        == prows(w0, pref(w0, ix, ig, q), ig.pg) by {
                }
                lemma_same_bij(w0, w1, ix, ig);
            }
            return Outcome::Full;
        };
        let ghost w1 = m.words();
        let ghost b1 = *blocks;
        proof {
            lemma_part_grow_keeps(b0, w0, b1, w1, ix, ig, p as int);
        }
        let had = match cur {
            Some((_, _, _, v)) => v.part != DELETED,
            None => false,
        };
        if had {
            let v = cur.unwrap().3;
            let pr0 = Self::pref_of(blocks, m, ix, ig, u64::from(v.part));
            proof {
                assert(tget(w0, ix.d, key) == Some(v));
                assert(pref(w1, ix, ig, v.part as int) == pref(w0, ix, ig, v.part as int));
                if v.part as int != p as int {
                    assert(prows(w1, pr0, ig.pg) == prows(w0, pr0, ig.pg));
                }
            }
            Partition::kill(blocks, m, pr0, ig.pg, u64::from(v.slot));
            proof {
                let w2 = m.words();
                assert forall|c: u32| #[trigger] in_seg(w2, pr0, c) == in_seg(w1, pr0, c) by {
                    if in_seg(w1, pr0, c) {
                        let i = choose|i: int| 0 <= i < pnb(w1, pr0) && #[trigger] pblk(w1, pr0, i) == c;
                        assert(pblk(w2, pr0, i) == c);
                    }
                    if in_seg(w2, pr0, c) {
                        let i = choose|i: int| 0 <= i < pnb(w2, pr0) && #[trigger] pblk(w2, pr0, i) == c;
                        assert(pblk(w1, pr0, i) == c);
                    }
                }
                assert(pref(w1, ix, ig, v.part as int) == pr0);
                lemma_part_op_keeps(b1, w1, w2, ix, ig, v.part as int);
            }
        }
        let ghost w2 = m.words();
        let nv = Val { stamp, part: p as u32, slot: sn as u32 };
        let ok = match cur {
            Some((tb, l, j, _)) => {
                proof {
                    // The table's blocks are as they were at w0.
                    crate::subject_table::lemma_slot_bound(crate::table_spec::spec_hash(key), crate::subject_table::depth(w0, ix.d));
                    let x = crate::subject_table::slot(crate::table_spec::spec_hash(key), crate::subject_table::depth(w0, ix.d)) as int;
                    assert(in_table(w0, ix.d, ix.d));
                    assert(in_table(w0, ix.d, crate::subject_table::dir_at(w0, ix.d, x)));
                    assert(bw(w1, ix.d) == bw(w0, ix.d));
                    assert(bw(w1, tb) == bw(w0, tb));
                    if had {
                        assert(in_table(w1, ix.d, ix.d));
                        assert(in_table(w1, ix.d, crate::subject_table::dir_at(w1, ix.d, x)));
                    }
                    assert(bw(w2, ix.d) == bw(w0, ix.d));
                    assert(bw(w2, tb) == bw(w0, tb));
                }
                SubjectTable::set(blocks, m, ix.d, key, tb, l, j, nv);
                true
            },
            None => SubjectTable::insert(blocks, m, ix.d, key, nv),
        };
        let ghost w3 = m.words();
        proof {
            lemma_table_op_keeps(b1, w2, *blocks, w3, ix, ig);
        }
        if !ok {
            // The table could not grow: retire the row just appended, so nothing refers to it.
            let pr2 = Self::pref_of(blocks, m, ix, ig, p);
            proof {
                assert(pref(w3, ix, ig, p as int) == pr);
                assert(sn < prows(w3, pr, ig.pg).len());
            }
            Partition::kill(blocks, m, pr2, ig.pg, sn);
            proof {
                let w4 = m.words();
                assert forall|c: u32| #[trigger] in_seg(w4, pr, c) == in_seg(w3, pr, c) by {
                    if in_seg(w3, pr, c) {
                        let i = choose|i: int| 0 <= i < pnb(w3, pr) && #[trigger] pblk(w3, pr, i) == c;
                        assert(pblk(w4, pr, i) == c);
                    }
                    if in_seg(w4, pr, c) {
                        let i = choose|i: int| 0 <= i < pnb(w4, pr) && #[trigger] pblk(w4, pr, i) == c;
                        assert(pblk(w3, pr, i) == c);
                    }
                }
                lemma_part_op_keeps(*blocks, w3, w4, ix, ig, p as int);
                Self::lemma_upsert_full_tail(w0, w1, w3, w4, ix, ig, p as int, rows0);
            }
            return Outcome::Full;
        }
        proof {
            Self::lemma_upsert_tail(w0, w1, w2, w3, ix, ig, key, stamp, p as int, payload@, rows0);
        }
        Outcome::Applied
    }

    /// Moves the live row `s` of partition `from` to a new row of partition `to`: the subject keeps
    /// its stamp and payload, so no view changes. `false` (nothing changed) when `to` or the table
    /// cannot grow.
    #[verifier::spinoff_prover]
    #[verifier::rlimit(100)]
    pub fn relocate<M: Mem>(blocks: &mut Blocks, m: &mut M, ix: Ix, ig: IGeom, from: u64, s: u64, to: u64) -> (ok: bool)
        requires
            index_wf(&*old(blocks), old(m).words(), ix, ig),
            from < npart(old(m).words(), ix),
            to < npart(old(m).words(), ix),
            s < prows(old(m).words(), pref(old(m).words(), ix, ig, from as int), ig.pg).len(),
            !prows(old(m).words(), pref(old(m).words(), ix, ig, from as int), ig.pg)[s as int].dead,
        ensures
            index_wf(&*final(blocks), final(m).words(), ix, ig),
            forall|k: Key| #[trigger] iview(final(m).words(), ix, ig, k) == iview(old(m).words(), ix, ig, k),
    {
        let ghost w0 = m.words();
        let prf = Self::pref_of(blocks, m, ix, ig, from);
        let key = Partition::key(blocks, m, prf, ig.pg, s);
        let n = ig.pg.seg.pw as usize;
        let mut payload: Vec<u32> = Vec::with_capacity(n);
        let mut z: usize = 0;
        while z < n
            invariant
                z <= n,
                payload@.len() == z,
            decreases n - z,
        {
            payload.push(0u32);
            z += 1;
        }
        Partition::payload_into(blocks, m, prf, ig.pg, s, payload.as_mut_slice());
        let cur = SubjectTable::get(blocks, m, ix.d, key);
        proof {
            reveal(rows_to_table);
            let row = prows(w0, prf, ig.pg)[s as int];
            assert(prows(w0, pref(w0, ix, ig, from as int), ig.pg)[s as int] == row);
            assert(tget(w0, ix.d, key) is Some && tget(w0, ix.d, key)->0.part == from && tget(w0, ix.d, key)->0.slot == s);
        }
        let v = match cur {
            Some((_, _, _, v)) => v,
            None => {
                return false;
            },
        };
        let r = Self::place(blocks, m, ix, ig, key, v.stamp, payload.as_slice(), to, cur);
        proof {
            // The key's view is its stamp and its row's payload, exactly what was placed.
            assert(iview(w0, ix, ig, key) == Some((v.stamp, Some(payload@))));
        }
        r == Outcome::Applied
    }

    /// Empties partition `p`, whose rows must all be dead, and frees its segments. `false` (nothing
    /// changed) when it still has a live row.
    #[verifier::spinoff_prover]
    #[verifier::rlimit(150)]
    pub fn clear_partition<M: Mem>(blocks: &mut Blocks, m: &mut M, ix: Ix, ig: IGeom, p: u64) -> (ok: bool)
        requires
            index_wf(&*old(blocks), old(m).words(), ix, ig),
            p < npart(old(m).words(), ix),
        ensures
            index_wf(&*final(blocks), final(m).words(), ix, ig),
            forall|k: Key| #[trigger] iview(final(m).words(), ix, ig, k) == iview(old(m).words(), ix, ig, k),
            npart(final(m).words(), ix) == npart(old(m).words(), ix),
            ok ==> prows(final(m).words(), pref(final(m).words(), ix, ig, p as int), ig.pg).len() == 0,
    {
        let ghost w0 = m.words();
        let ghost b0 = *blocks;
        let pr = Self::pref_of(blocks, m, ix, ig, p);
        if Partition::live(blocks, m, pr, ig.pg) != 0 {
            return false;
        }
        proof {
            crate::partition::lemma_live_zero(prows(w0, pr, ig.pg));
            reveal(layout_ok);
        }
        let nb = u64::from(BlockIo::read(blocks, m, pr.rb, pr.ro + 2));
        let mut segs: Vec<u32> = Vec::new();
        let mut i: u64 = 0;
        while i < nb
            invariant
                i <= nb,
                nb == pnb(w0, pr),
                nb <= ig.pg.maxb,
                part_wf(&b0, w0, pr, ig.pg),
                m.words() == w0,
                *blocks == b0,
                segs@.len() == i,
                forall|t: int| 0 <= t < i ==> #[trigger] segs@[t] == pblk(w0, pr, t),
            decreases nb - i,
        {
            let b = BlockIo::read(blocks, m, pr.rb, pr.ro + 3 + i);
            segs.push(b);
            i += 1;
        }
        Partition::init(blocks, m, pr, ig.pg);
        let ghost w1 = m.words();
        proof {
            assert forall|c: u32| #[trigger] in_seg(w1, pr, c) implies in_seg(w0, pr, c) by {
                let ii = choose|ii: int| 0 <= ii < pnb(w1, pr) && #[trigger] pblk(w1, pr, ii) == c;
            }
            assert(crate::partition::part_frame(&b0, w0, w1, pr, ig.pg)) by {
                assert forall|c: u32|
                    #![trigger bw(w1, c)]
                    b0.owned(c) && !crate::partition::in_part(w0, pr, c) implies bw(w1, c) == bw(w0, c) by {
                    assert(c != pr.rb);
                }
            }
            lemma_part_op_keeps(b0, w0, w1, ix, ig, p as int);
            assert(pref(w1, ix, ig, p as int) == pr);
            lemma_clear_bij(w0, w1, ix, ig, p as int);
            // The old segments now belong to nothing in the index.
            assert forall|t: int| 0 <= t < nb implies b0.owned(#[trigger] segs@[t]) && !in_index(w1, ix, ig, segs@[t]) by {
                let c = segs@[t];
                assert(in_seg(w0, pr, c));
                assert(pref(w0, ix, ig, p as int) == pr);
                assert(!in_table(w0, ix.d, c) && c != ix.root);
                assert(in_table(w1, ix.d, c) == in_table(w0, ix.d, c));
                if exists|j: int| 0 <= j < nrec(w1, ix, ig) && #[trigger] recblk(w1, ix, j) == c {
                    let j = choose|j: int| 0 <= j < nrec(w1, ix, ig) && #[trigger] recblk(w1, ix, j) == c;
                    assert(ix.root != pr.rb) by {
                        lemma_rec_in_use(p as int, npart(w0, ix), ig.k as int);
                        assert(recblk(w0, ix, p as int / ig.k as int) == pr.rb);
                    }
                    assert(bw(w1, ix.root) == bw(w0, ix.root));
                    assert(recblk(w0, ix, j) == c);
                }
                if exists|q: int| 0 <= q < npart(w1, ix) && #[trigger] in_seg(w1, pref(w1, ix, ig, q), c) {
                    let q = choose|q: int| 0 <= q < npart(w1, ix) && #[trigger] in_seg(w1, pref(w1, ix, ig, q), c);
                    if q == p as int {
                        assert(pref(w1, ix, ig, q) == pr);
                        let ii = choose|ii: int| 0 <= ii < pnb(w1, pr) && #[trigger] pblk(w1, pr, ii) == c;
                    } else {
                        assert(pref(w1, ix, ig, q) == pref(w0, ix, ig, q));
                        assert(in_seg(w0, pref(w0, ix, ig, q), c));
                    }
                }
            }
        }
        let mut i: u64 = 0;
        while i < nb
            invariant
                i <= nb,
                segs@.len() == nb,
                nb <= ig.pg.maxb,
                forall|t: int| 0 <= t < nb ==> #[trigger] segs@[t] == pblk(w0, pr, t),
                nb == pnb(w0, pr),
                p < npart(w0, ix),
                part_wf(&b0, w0, pr, ig.pg),
                index_wf(&*blocks, m.words(), ix, ig),
                forall|k: Key| #[trigger] iview(m.words(), ix, ig, k) == iview(w0, ix, ig, k),
                npart(m.words(), ix) == npart(w0, ix),
                pref(m.words(), ix, ig, p as int) == pr,
                prows(m.words(), pr, ig.pg).len() == 0,
                forall|t: int| i <= t < nb ==> blocks.owned(#[trigger] segs@[t]) && !in_index(m.words(), ix, ig, segs@[t]),
            decreases nb - i,
        {
            let ghost wa = m.words();
            let ghost ba = *blocks;
            let b = segs[i as usize];
            proof {
                assert(segs@[i as int] == b);
            }
            blocks.free(m, b);
            proof {
                let wb = m.words();
                assert forall|c: u32| #![trigger in_index(wa, ix, ig, c)] in_index(wa, ix, ig, c) implies blocks.owned(c) && bw(wb, c) == bw(wa, c) by {
                    assert(c != b);
                    reveal(layout_ok);
                    assert(ba.owned(c)) by {
                        if in_table(wa, ix.d, c) {
                            if c != ix.d {
                                let x = choose|x: int|
                                    0 <= x < crate::subject_table::nslots(crate::subject_table::depth(wa, ix.d)) && #[trigger] crate::subject_table::dir_at(wa, ix.d, x) == c;
                            }
                        } else if c == ix.root {
                        } else if exists|j: int| 0 <= j < nrec(wa, ix, ig) && #[trigger] recblk(wa, ix, j) == c {
                            let j = choose|j: int| 0 <= j < nrec(wa, ix, ig) && #[trigger] recblk(wa, ix, j) == c;
                        } else {
                            let q = choose|q: int| 0 <= q < npart(wa, ix) && #[trigger] in_seg(wa, pref(wa, ix, ig, q), c);
                            let ii = choose|ii: int| 0 <= ii < pnb(wa, pref(wa, ix, ig, q)) && #[trigger] pblk(wa, pref(wa, ix, ig, q), ii) == c;
                            assert(part_wf(&ba, wa, pref(wa, ix, ig, q), ig.pg));
                        }
                    }
                    crate::blocks::lemma_base_monotone(c, ba.high_water);
                    assert(bw(wb, c) =~= bw(wa, c)) by {
                        assert forall|x: int| 0 <= x < BLOCK_WORDS implies #[trigger] bw(wb, c)[x] == bw(wa, c)[x] by {
                            assert(wb[crate::blocks::base(c) + x] == wa[crate::blocks::base(c) + x]);
                        }
                    }
                }
                lemma_index_transfer(ba, wa, *blocks, wb, ix, ig);
                assert(pref(wb, ix, ig, p as int) == pref(wa, ix, ig, p as int));
                assert(bw(wb, pr.rb) == bw(wa, pr.rb)) by {
                    reveal(layout_ok);
                    lemma_rec_in_use(p as int, npart(wa, ix), ig.k as int);
                    assert(in_index(wa, ix, ig, recblk(wa, ix, p as int / ig.k as int)));
                }
                assert forall|t: int| i + 1 <= t < nb implies blocks.owned(#[trigger] segs@[t]) && !in_index(wb, ix, ig, segs@[t]) by {
                    assert(segs@[t] != b) by {
                        assert(pblk(w0, pr, t) != pblk(w0, pr, i as int));
                    }
                }
            }
            i += 1;
        }
        true
    }

    /// The number of partitions.
    #[expect(unused_variables, reason = "`ig` shapes the contract only.")]
    pub fn count<M: Mem>(blocks: &Blocks, m: &M, ix: Ix, ig: IGeom) -> (r: u64)
        requires
            index_wf(blocks, m.words(), ix, ig),
        ensures
            r == npart(m.words(), ix),
    {
        proof {
            reveal(layout_ok);
        }
        u64::from(BlockIo::read(blocks, m, ix.root, 0))
    }

    /// Reads partition `p`'s centroid into `dst`.
    #[verifier::spinoff_prover]
    pub fn centroid_into<M: Mem>(blocks: &Blocks, m: &M, ix: Ix, ig: IGeom, p: u64, dst: &mut [u32])
        requires
            index_wf(blocks, m.words(), ix, ig),
            p < npart(m.words(), ix),
            old(dst)@.len() == ig.cw,
        ensures
            final(dst)@ == centroid(m.words(), ix, ig, p as int),
    {
        let pr = Self::pref_of(blocks, m, ix, ig, p);
        proof {
            lemma_record_range(ig, p as int, p as int);
            assert(pr.ro as int == (p as int % ig.k as int) * rw(ig));
        }
        BlockIo::read_words(blocks, m, pr.rb, pr.ro + 3 + ig.pg.maxb, dst);
    }

    /// Sets partition `p`'s centroid; the index, every view and every other centroid are unchanged.
    #[verifier::spinoff_prover]
    #[verifier::rlimit(60)]
    pub fn set_centroid<M: Mem>(blocks: &Blocks, m: &mut M, ix: Ix, ig: IGeom, p: u64, c: &[u32])
        requires
            index_wf(blocks, old(m).words(), ix, ig),
            p < npart(old(m).words(), ix),
            c@.len() == ig.cw,
        ensures
            index_wf(blocks, final(m).words(), ix, ig),
            forall|k: Key| #[trigger] iview(final(m).words(), ix, ig, k) == iview(old(m).words(), ix, ig, k),
            npart(final(m).words(), ix) == npart(old(m).words(), ix),
            centroid(final(m).words(), ix, ig, p as int) == c@,
            forall|q: int| 0 <= q < npart(old(m).words(), ix) && q != p ==> #[trigger] centroid(final(m).words(), ix, ig, q) == centroid(old(m).words(), ix, ig, q),
    {
        let ghost w0 = m.words();
        let pr = Self::pref_of(blocks, m, ix, ig, p);
        proof {
            lemma_record_range(ig, p as int, p as int);
            assert(pr.ro as int == (p as int % ig.k as int) * rw(ig));
        }
        BlockIo::write_words(blocks, m, pr.rb, pr.ro + 3 + ig.pg.maxb, c);
        proof {
            let w1 = m.words();
            let lo = pr.ro + 3 + ig.pg.maxb;
            assert forall|x: int|
                0 <= x < BLOCK_WORDS && !(lo <= x < pr.ro + rw(ig)) implies #[trigger] bw(w1, pr.rb)[x] == bw(w0, pr.rb)[x] by {}
            lemma_centroid_write(*blocks, w0, w1, ix, ig, p as int);
            assert(pref(w1, ix, ig, p as int) == pr);
            assert(centroid(w1, ix, ig, p as int) =~= c@);
        }
    }

    /// Whether row `s` of partition `pr` holds exactly `payload`.
    pub fn payload_eq<M: Mem>(blocks: &Blocks, m: &M, pr: PRef, pg: PGeom, s: u64, payload: &[u32]) -> (r: bool)
        requires
            part_wf(blocks, m.words(), pr, pg),
            s < prows(m.words(), pr, pg).len(),
            payload@.len() == pg.seg.pw,
        ensures
            r == (prows(m.words(), pr, pg)[s as int].payload == payload@),
    {
        let n = payload.len();
        let mut buf: Vec<u32> = Vec::with_capacity(n);
        let mut z: usize = 0;
        while z < n
            invariant
                z <= n,
                buf@.len() == z,
            decreases n - z,
        {
            buf.push(0u32);
            z += 1;
        }
        Partition::payload_into(blocks, m, pr, pg, s, buf.as_mut_slice());
        let mut t: usize = 0;
        while t < n
            invariant
                t <= n,
                n == payload@.len(),
                buf@.len() == n,
                buf@ == prows(m.words(), pr, pg)[s as int].payload,
                forall|x: int| 0 <= x < t ==> #[trigger] buf@[x] == payload@[x],
            decreases n - t,
        {
            if buf[t] != payload[t] {
                return false;
            }
            t += 1;
        }
        proof {
            assert(buf@ =~= payload@);
        }
        true
    }

    /// Applies an upsert stamped `stamp` for `key`, placing a new row in partition `p`.
    #[verifier::spinoff_prover]
    #[verifier::rlimit(400)]
    #[expect(clippy::too_many_arguments, clippy::collapsible_match, clippy::manual_map, reason = "Verus needs the clock built by hand from each arm, so the matches stay explicit.")]
    pub fn apply_upsert<M: Mem>(
        blocks: &mut Blocks,
        m: &mut M,
        ix: Ix,
        ig: IGeom,
        key: Key,
        stamp: u64,
        payload: &[u32],
        p: u64,
    ) -> (r: Outcome)
        requires
            index_wf(&*old(blocks), old(m).words(), ix, ig),
            payload@.len() == ig.pg.seg.pw,
            p < npart(old(m).words(), ix),
        ensures
            index_wf(&*final(blocks), final(m).words(), ix, ig),
            forall|k2: Key| k2 != key ==> #[trigger] iview(final(m).words(), ix, ig, k2) == iview(old(m).words(), ix, ig, k2),
            r == Outcome::Applied ==> iview(final(m).words(), ix, ig, key) == Some((stamp, Some(payload@)))
                && (iview(old(m).words(), ix, ig, key) is None || stamp > iview(old(m).words(), ix, ig, key).unwrap().0),
            r != Outcome::Applied ==> iview(final(m).words(), ix, ig, key) == iview(old(m).words(), ix, ig, key),
            r == Outcome::Ignored ==> iview(old(m).words(), ix, ig, key) is Some && (stamp < iview(old(m).words(), ix, ig, key).unwrap().0
                || (stamp == iview(old(m).words(), ix, ig, key).unwrap().0 && iview(old(m).words(), ix, ig, key).unwrap().1 == Some(payload@))),
            r == Outcome::Conflict ==> iview(old(m).words(), ix, ig, key) is Some && stamp == iview(old(m).words(), ix, ig, key).unwrap().0
                && iview(old(m).words(), ix, ig, key).unwrap().1 != Some(payload@),
    {
        let ghost w0 = m.words();
        let ghost b0 = *blocks;
        proof {
            reveal(layout_ok);
            reveal(table_to_rows);
            assert(npart(w0, ix) < DELETED) by {
                assert(ig.k * (BLOCK_WORDS - 1) < DELETED) by (nonlinear_arith)
                    requires
                        ig.k * rw(ig) <= BLOCK_WORDS,
                        rw(ig) >= 4,
                ;
            }
        }
        let cur = SubjectTable::get(blocks, m, ix.d, key);
        let same = match cur {
            Some((_, _, _, v)) => {
                if v.stamp == stamp && v.part != DELETED {
                    let pr0 = Self::pref_of(blocks, m, ix, ig, u64::from(v.part));
                    Self::payload_eq(blocks, m, pr0, ig.pg, u64::from(v.slot), payload)
                } else {
                    false
                }
            },
            None => false,
        };
        let clock = match cur {
            Some((_, _, _, v)) => Some(crate::clock::Clock { stamp: v.stamp, live: v.part != DELETED }),
            None => None,
        };
        match crate::clock::decide(clock, stamp, same) {
            crate::clock::Decision::Ignore => {
                return Outcome::Ignored;
            },
            crate::clock::Decision::Conflict => {
                return Outcome::Conflict;
            },
            crate::clock::Decision::Apply => {},
        }
        Self::place(blocks, m, ix, ig, key, stamp, payload, p, cur)
    }

    /// The upsert's last state, from what each step did, satisfies the correspondence.
    #[verifier::spinoff_prover]
    #[verifier::rlimit(200)]
    proof fn lemma_upsert_tail(
        w0: Seq<u32>,
        w1: Seq<u32>,
        w2: Seq<u32>,
        w3: Seq<u32>,
        ix: Ix,
        ig: IGeom,
        key: Key,
        stamp: u64,
        p: int,
        payload: Seq<u32>,
        rows0: Seq<crate::rows::Row>,
    )
        requires
            table_to_rows(w0, ix, ig),
            rows_to_table(w0, ix, ig),
            npart(w0, ix) < DELETED,
            0 <= p < npart(w0, ix),
            rows0 == prows(w0, pref(w0, ix, ig, p), ig.pg),
            rows0.len() < 0x1000_0000,
            // Step 1: the append.
            npart(w1, ix) == npart(w0, ix),
            forall|q: int| 0 <= q < npart(w0, ix) ==> #[trigger] pref(w1, ix, ig, q) == pref(w0, ix, ig, q),
            forall|q: int|
                #![trigger pref(w1, ix, ig, q)]
                0 <= q < npart(w0, ix) && q != p ==> prows(w1, pref(w1, ix, ig, q), ig.pg) == prows(w0, pref(w0, ix, ig, q), ig.pg),
            prows(w1, pref(w0, ix, ig, p), ig.pg) == rows0.push(crate::rows::Row { key, dead: false, payload }),
            forall|k: Key| #[trigger] tget(w1, ix.d, k) == tget(w0, ix.d, k),
            // Step 2: the old row's kill, if the key had a live row.
            npart(w2, ix) == npart(w1, ix),
            forall|q: int| 0 <= q < npart(w1, ix) ==> #[trigger] pref(w2, ix, ig, q) == pref(w1, ix, ig, q),
            forall|k: Key| #[trigger] tget(w2, ix.d, k) == tget(w1, ix.d, k),
            tget(w0, ix.d, key) is Some && tget(w0, ix.d, key)->0.part != DELETED ==> {
                let v = tget(w0, ix.d, key)->0;
                &&& prows(w2, pref(w1, ix, ig, v.part as int), ig.pg) == prows(w1, pref(w1, ix, ig, v.part as int), ig.pg).update(
                    v.slot as int,
                    crate::rows::Row { dead: true, ..prows(w1, pref(w1, ix, ig, v.part as int), ig.pg)[v.slot as int] },
                )
                &&& forall|q: int|
                    #![trigger pref(w2, ix, ig, q)]
                    0 <= q < npart(w1, ix) && q != v.part ==> prows(w2, pref(w2, ix, ig, q), ig.pg) == prows(w1, pref(w1, ix, ig, q), ig.pg)
            },
            !(tget(w0, ix.d, key) is Some && tget(w0, ix.d, key)->0.part != DELETED) ==> w2 == w1,
            // Step 3: the table write.
            npart(w3, ix) == npart(w2, ix),
            forall|q: int|
                #![trigger pref(w3, ix, ig, q)]
                0 <= q < npart(w2, ix) ==> pref(w3, ix, ig, q) == pref(w2, ix, ig, q) && prows(w3, pref(w3, ix, ig, q), ig.pg) == prows(
                    w2,
                    pref(w2, ix, ig, q),
                    ig.pg,
                ),
            tget(w3, ix.d, key) == Some(Val { stamp, part: p as u32, slot: rows0.len() as u32 }),
            forall|k2: Key| k2 != key ==> #[trigger] tget(w3, ix.d, k2) == tget(w2, ix.d, k2),
        ensures
            table_to_rows(w3, ix, ig),
            rows_to_table(w3, ix, ig),
            forall|k2: Key| k2 != key ==> #[trigger] iview(w3, ix, ig, k2) == iview(w0, ix, ig, k2),
            iview(w3, ix, ig, key) == Some((stamp, Some(payload))),
    {
        reveal(table_to_rows);
        let had = tget(w0, ix.d, key) is Some && tget(w0, ix.d, key)->0.part != DELETED;
        assert forall|q: int| 0 <= q < npart(w0, ix) implies #[trigger] pref(w3, ix, ig, q) == pref(w0, ix, ig, q) by {
            assert(pref(w1, ix, ig, q) == pref(w0, ix, ig, q));
            assert(pref(w2, ix, ig, q) == pref(w1, ix, ig, q));
            assert(pref(w3, ix, ig, q) == pref(w2, ix, ig, q));
        }
        // prows(w3, q) == prows(w2, q), and w2 is w1 with the old row killed.
        assert forall|q: int|
            #![trigger pref(w0, ix, ig, q)]
            0 <= q < npart(w0, ix) implies prows(w3, pref(w0, ix, ig, q), ig.pg) == prows(w2, pref(w0, ix, ig, q), ig.pg) by {
            assert(pref(w1, ix, ig, q) == pref(w0, ix, ig, q));
            assert(pref(w2, ix, ig, q) == pref(w1, ix, ig, q));
            assert(pref(w3, ix, ig, q) == pref(w2, ix, ig, q));
        }
        assert forall|q: int|
            #![trigger pref(w0, ix, ig, q)]
            0 <= q < npart(w0, ix) implies prows(w1, pref(w0, ix, ig, q), ig.pg) == if q == p {
                rows0.push(crate::rows::Row { key, dead: false, payload })
            } else {
                prows(w0, pref(w0, ix, ig, q), ig.pg)
            } by {
            assert(pref(w1, ix, ig, q) == pref(w0, ix, ig, q));
        }
        if had {
            let v = tget(w0, ix.d, key)->0;
            assert(tget(w0, ix.d, key) is Some);
            assert(pref(w1, ix, ig, v.part as int) == pref(w0, ix, ig, v.part as int));
            assert forall|q: int|
                #![trigger pref(w0, ix, ig, q)]
                0 <= q < npart(w0, ix) && q != v.part implies prows(w2, pref(w0, ix, ig, q), ig.pg) == prows(w1, pref(w0, ix, ig, q), ig.pg) by {
                assert(pref(w1, ix, ig, q) == pref(w0, ix, ig, q));
                assert(pref(w2, ix, ig, q) == pref(w1, ix, ig, q));
            }
        }
        assert forall|q: int|
            #![trigger pref(w0, ix, ig, q)]
            0 <= q < npart(w0, ix) implies prows(w3, pref(w0, ix, ig, q), ig.pg).len() == prows(w0, pref(w0, ix, ig, q), ig.pg).len()
                + if q == p { 1int } else { 0int } by {}
        assert forall|q: int, t: int|
            0 <= q < npart(w0, ix) && 0 <= t < prows(w0, pref(w0, ix, ig, q), ig.pg).len() implies #[trigger] prows(
                w3,
                pref(w0, ix, ig, q),
                ig.pg,
            )[t] == if tget(w0, ix.d, key) is Some && tget(w0, ix.d, key)->0.part != DELETED && q == tget(w0, ix.d, key)->0.part
                && t == tget(w0, ix.d, key)->0.slot {
                crate::rows::Row { dead: true, ..prows(w0, pref(w0, ix, ig, q), ig.pg)[t] }
            } else {
                prows(w0, pref(w0, ix, ig, q), ig.pg)[t]
            } by {
            assert(prows(w3, pref(w0, ix, ig, q), ig.pg) == prows(w2, pref(w0, ix, ig, q), ig.pg));
        }
        assert(prows(w3, pref(w0, ix, ig, p), ig.pg)[rows0.len() as int] == (crate::rows::Row { key, dead: false, payload })) by {
            assert(prows(w3, pref(w0, ix, ig, p), ig.pg) == prows(w2, pref(w0, ix, ig, p), ig.pg));
            if had {
                let v = tget(w0, ix.d, key)->0;
                assert(tget(w0, ix.d, key) is Some);
                assert((v.slot as int) < prows(w0, pref(w0, ix, ig, v.part as int), ig.pg).len());
            }
        }
        assert forall|k2: Key| k2 != key implies #[trigger] tget(w3, ix.d, k2) == tget(w0, ix.d, k2) by {}
        lemma_upsert_bij(w0, w3, ix, ig, key, stamp, p, payload);
    }

    /// The upsert's state after a full table and the appended row's kill keeps everything as it was.
    #[verifier::spinoff_prover]
    #[verifier::rlimit(100)]
    proof fn lemma_upsert_full_tail(
        w0: Seq<u32>,
        w1: Seq<u32>,
        w3: Seq<u32>,
        w4: Seq<u32>,
        ix: Ix,
        ig: IGeom,
        p: int,
        rows0: Seq<crate::rows::Row>,
    )
        requires
            table_to_rows(w0, ix, ig),
            rows_to_table(w0, ix, ig),
            0 <= p < npart(w0, ix),
            rows0 == prows(w0, pref(w0, ix, ig, p), ig.pg),
            npart(w1, ix) == npart(w0, ix),
            forall|q: int| 0 <= q < npart(w0, ix) ==> #[trigger] pref(w1, ix, ig, q) == pref(w0, ix, ig, q),
            forall|q: int|
                #![trigger pref(w1, ix, ig, q)]
                0 <= q < npart(w0, ix) && q != p ==> prows(w1, pref(w1, ix, ig, q), ig.pg) == prows(w0, pref(w0, ix, ig, q), ig.pg),
            prows(w1, pref(w0, ix, ig, p), ig.pg).len() == rows0.len() + 1,
            forall|t: int| 0 <= t < rows0.len() ==> #[trigger] prows(w1, pref(w0, ix, ig, p), ig.pg)[t] == rows0[t],
            npart(w3, ix) == npart(w1, ix),
            forall|q: int|
                #![trigger pref(w3, ix, ig, q)]
                0 <= q < npart(w1, ix) ==> pref(w3, ix, ig, q) == pref(w1, ix, ig, q) && prows(w3, pref(w3, ix, ig, q), ig.pg) == prows(
                    w1,
                    pref(w1, ix, ig, q),
                    ig.pg,
                ),
            forall|k: Key| #[trigger] tget(w3, ix.d, k) == tget(w0, ix.d, k),
            npart(w4, ix) == npart(w3, ix),
            forall|q: int| 0 <= q < npart(w3, ix) ==> #[trigger] pref(w4, ix, ig, q) == pref(w3, ix, ig, q),
            forall|q: int|
                #![trigger pref(w4, ix, ig, q)]
                0 <= q < npart(w3, ix) && q != p ==> prows(w4, pref(w4, ix, ig, q), ig.pg) == prows(w3, pref(w3, ix, ig, q), ig.pg),
            prows(w4, pref(w3, ix, ig, p), ig.pg) == prows(w3, pref(w3, ix, ig, p), ig.pg).update(
                rows0.len() as int,
                crate::rows::Row { dead: true, ..prows(w3, pref(w3, ix, ig, p), ig.pg)[rows0.len() as int] },
            ),
            forall|k: Key| #[trigger] tget(w4, ix.d, k) == tget(w3, ix.d, k),
        ensures
            table_to_rows(w4, ix, ig),
            rows_to_table(w4, ix, ig),
            forall|k: Key| #[trigger] iview(w4, ix, ig, k) == iview(w0, ix, ig, k),
    {
        assert forall|q: int| 0 <= q < npart(w0, ix) implies #[trigger] pref(w4, ix, ig, q) == pref(w0, ix, ig, q) by {
            assert(pref(w1, ix, ig, q) == pref(w0, ix, ig, q));
            assert(pref(w3, ix, ig, q) == pref(w1, ix, ig, q));
            assert(pref(w4, ix, ig, q) == pref(w3, ix, ig, q));
        }
        assert forall|q: int|
            #![trigger pref(w0, ix, ig, q)]
            0 <= q < npart(w0, ix) implies prows(w4, pref(w0, ix, ig, q), ig.pg).len() == prows(w0, pref(w0, ix, ig, q), ig.pg).len()
                + if q == p { 1int } else { 0int } by {
            assert(pref(w1, ix, ig, q) == pref(w0, ix, ig, q));
            assert(pref(w3, ix, ig, q) == pref(w1, ix, ig, q));
            assert(pref(w4, ix, ig, q) == pref(w3, ix, ig, q));
        }
        assert forall|q: int, t: int|
            0 <= q < npart(w0, ix) && 0 <= t < prows(w0, pref(w0, ix, ig, q), ig.pg).len() implies #[trigger] prows(
                w4,
                pref(w0, ix, ig, q),
                ig.pg,
            )[t] == prows(w0, pref(w0, ix, ig, q), ig.pg)[t] by {
            assert(pref(w1, ix, ig, q) == pref(w0, ix, ig, q));
            assert(pref(w3, ix, ig, q) == pref(w1, ix, ig, q));
            assert(pref(w4, ix, ig, q) == pref(w3, ix, ig, q));
        }
        assert(prows(w4, pref(w0, ix, ig, p), ig.pg)[rows0.len() as int].dead) by {
            assert(pref(w3, ix, ig, p) == pref(w0, ix, ig, p));
        }
        lemma_dead_row_bij(w0, w4, ix, ig, p);
    }
}

} // verus!

#[cfg(test)]
mod tests {
    use super::{IGeom, Index, Outcome};
    use crate::blocks::Blocks;
    use crate::bucket::{DELETED, Key};
    use crate::mem::VecMem;
    use crate::partition::{PGeom, Partition};
    use crate::rows::Geom;
    use crate::subject_table::SubjectTable;
    use std::collections::HashMap;

    fn rng(seed: &mut u64) -> u64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed
    }

    /// What the index holds for `key`: its stamp, and its row's payload when live.
    fn lookup(
        blocks: &Blocks,
        m: &VecMem,
        ix: super::Ix,
        ig: IGeom,
        key: Key,
    ) -> Option<(u64, Option<Vec<u32>>)> {
        let (_, _, _, v) = SubjectTable::get(blocks, m, ix.d, key)?;
        if v.part == DELETED {
            return Some((v.stamp, None));
        }
        let pr = Index::pref_of(blocks, m, ix, ig, u64::from(v.part));
        let mut buf = vec![0u32; ig.pg.seg.pw as usize];
        Partition::payload_into(blocks, m, pr, ig.pg, u64::from(v.slot), &mut buf);
        assert!(!Partition::is_dead(blocks, m, pr, ig.pg, u64::from(v.slot)));
        assert_eq!(Partition::key(blocks, m, pr, ig.pg, u64::from(v.slot)), key);
        Some((v.stamp, Some(buf)))
    }

    #[test]
    fn index_follows_last_writer_wins() {
        let mut m = VecMem::new();
        let mut blocks = Blocks::format(&mut m).expect("format");
        let ig = IGeom {
            pg: PGeom {
                seg: Geom { rows: 8, pw: 4 },
                maxb: 64,
            },
            k: 50,
            cw: 4,
        };
        let ix = Index::create(&mut blocks, &mut m, ig).expect("create");
        let nparts = 6u64;
        for p in 0..nparts {
            assert_eq!(Index::add_partition(&mut blocks, &mut m, ix, ig), Some(p));
        }
        let mut model: HashMap<Key, (u64, Option<Vec<u32>>)> = HashMap::new();
        let mut seed = 0xDEAD_BEEF_CAFE_F00Du64;
        let mut seen = [0usize; 3];
        let mut outcomes: HashMap<Outcome, usize> = HashMap::new();
        for step in 0..6000u64 {
            let r = rng(&mut seed);
            let key = Key {
                shard: (r % 2) as u32,
                vertex: ((r >> 4) % 300) as u32,
                passage: 0,
            };
            let stamp = (r >> 12) % 4000;
            let before = model.get(&key).cloned();
            if r % 7 == 1 {
                // Redeliver the subject's current stamp: identical content is a duplicate, anything
                // else breaks the stamp premise and must be refused as a conflict.
                if let Some((s, cur)) = before.clone() {
                    let altered = vec![s as u32 ^ 1, key.vertex, 9, 9];
                    let (out, expect) = match (&cur, r % 3) {
                        (Some(p), 0) => (
                            Index::apply_upsert(&mut blocks, &mut m, ix, ig, key, s, p, 0),
                            Outcome::Ignored,
                        ),
                        (Some(_), 1) => (
                            Index::apply_remove(&mut blocks, &mut m, ix, ig, key, s),
                            Outcome::Conflict,
                        ),
                        (Some(_), _) => (
                            Index::apply_upsert(&mut blocks, &mut m, ix, ig, key, s, &altered, 1),
                            Outcome::Conflict,
                        ),
                        (None, 0) => (
                            Index::apply_remove(&mut blocks, &mut m, ix, ig, key, s),
                            Outcome::Ignored,
                        ),
                        (None, _) => (
                            Index::apply_upsert(&mut blocks, &mut m, ix, ig, key, s, &altered, 2),
                            Outcome::Conflict,
                        ),
                    };
                    assert_eq!(out, expect, "redelivery at step {step}");
                    *outcomes.entry(out).or_default() += 1;
                    continue;
                }
            }
            if r % 5 == 0 {
                let out = Index::apply_remove(&mut blocks, &mut m, ix, ig, key, stamp);
                let expect = match &before {
                    None => Outcome::Applied,
                    Some((s, _)) if stamp > *s => Outcome::Applied,
                    Some((s, None)) if stamp == *s => Outcome::Ignored,
                    Some((s, Some(_))) if stamp == *s => Outcome::Conflict,
                    Some(_) => Outcome::Ignored,
                };
                assert_eq!(out, expect, "remove at step {step}");
                *outcomes.entry(out).or_default() += 1;
                if out == Outcome::Applied {
                    model.insert(key, (stamp, None));
                }
            } else {
                let payload = vec![stamp as u32, key.vertex, (r >> 40) as u32 % 3, 7];
                let p = (r >> 50) % nparts;
                let out = Index::apply_upsert(&mut blocks, &mut m, ix, ig, key, stamp, &payload, p);
                let expect = match &before {
                    None => Outcome::Applied,
                    Some((s, _)) if stamp > *s => Outcome::Applied,
                    Some((s, Some(old))) if stamp == *s && *old == payload => Outcome::Ignored,
                    Some((s, _)) if stamp == *s => Outcome::Conflict,
                    Some(_) => Outcome::Ignored,
                };
                assert_eq!(out, expect, "upsert at step {step}");
                *outcomes.entry(out).or_default() += 1;
                if out == Outcome::Applied {
                    model.insert(key, (stamp, Some(payload)));
                }
            }
            seen[match before {
                None => 0,
                Some((_, None)) => 1,
                Some((_, Some(_))) => 2,
            }] += 1;
            if step % 500 == 0 {
                for (k, v) in &model {
                    assert_eq!(
                        lookup(&blocks, &m, ix, ig, *k),
                        Some(v.clone()),
                        "step {step}"
                    );
                }
            }
        }
        for (k, v) in &model {
            assert_eq!(lookup(&blocks, &m, ix, ig, *k), Some(v.clone()));
        }
        // Live rows equal live subjects across the partitions.
        let live: u64 = (0..nparts)
            .map(|p| Partition::live(&blocks, &m, Index::pref_of(&blocks, &m, ix, ig, p), ig.pg))
            .sum();
        let live_model = model.values().filter(|(_, p)| p.is_some()).count() as u64;
        assert_eq!(live, live_model);
        assert!(
            seen.iter().all(|&c| c > 0),
            "the workload should meet every clock state: {seen:?}"
        );
        for o in [Outcome::Applied, Outcome::Ignored, Outcome::Conflict] {
            assert!(
                outcomes.get(&o).copied().unwrap_or(0) > 0,
                "no {o:?} in {outcomes:?}"
            );
        }
    }

    #[test]
    fn relocating_and_clearing_keep_every_view() {
        let mut m = VecMem::new();
        let mut blocks = Blocks::format(&mut m).expect("format");
        let ig = IGeom {
            pg: PGeom {
                seg: Geom { rows: 8, pw: 4 },
                maxb: 64,
            },
            k: 50,
            cw: 4,
        };
        let ix = Index::create(&mut blocks, &mut m, ig).expect("create");
        for p in 0..3u64 {
            assert_eq!(Index::add_partition(&mut blocks, &mut m, ix, ig), Some(p));
        }
        let mut model: HashMap<Key, (u64, Option<Vec<u32>>)> = HashMap::new();
        for v in 0..200u32 {
            let key = Key {
                shard: 0,
                vertex: v,
                passage: 0,
            };
            let payload = vec![v, v * 3, 1, 2];
            assert_eq!(
                Index::apply_upsert(&mut blocks, &mut m, ix, ig, key, 10, &payload, 0),
                Outcome::Applied
            );
            model.insert(key, (10, Some(payload)));
        }
        for v in (0..200u32).step_by(3) {
            let key = Key {
                shard: 0,
                vertex: v,
                passage: 0,
            };
            assert_eq!(
                Index::apply_remove(&mut blocks, &mut m, ix, ig, key, 11),
                Outcome::Applied
            );
            model.insert(key, (11, None));
        }
        // Clearing refuses while live rows remain.
        assert!(!Index::clear_partition(&mut blocks, &mut m, ix, ig, 0));
        // Move partition 0's live rows to partition 1, then clear 0.
        let p0 = Index::pref_of(&blocks, &m, ix, ig, 0);
        let n0 = Partition::len(&blocks, &m, p0, ig.pg);
        for s in 0..n0 {
            if !Partition::is_dead(&blocks, &m, p0, ig.pg, s) {
                assert!(Index::relocate(&mut blocks, &mut m, ix, ig, 0, s, 1));
            }
        }
        for (k, v) in &model {
            assert_eq!(lookup(&blocks, &m, ix, ig, *k), Some(v.clone()));
        }
        assert!(Index::clear_partition(&mut blocks, &mut m, ix, ig, 0));
        let p0 = Index::pref_of(&blocks, &m, ix, ig, 0);
        assert_eq!(Partition::len(&blocks, &m, p0, ig.pg), 0);
        for (k, v) in &model {
            assert_eq!(lookup(&blocks, &m, ix, ig, *k), Some(v.clone()));
        }
        // The freed segments are reused: writing as many rows again does not grow memory.
        let high_water = blocks.high_water;
        for v in 0..n0 as u32 {
            let key = Key {
                shard: 1,
                vertex: v,
                passage: 0,
            };
            let payload = vec![v, 0, 0, 0];
            assert_eq!(
                Index::apply_upsert(&mut blocks, &mut m, ix, ig, key, 20, &payload, 0),
                Outcome::Applied
            );
            model.insert(key, (20, Some(payload)));
        }
        assert_eq!(blocks.high_water, high_water);
        for (k, v) in &model {
            assert_eq!(lookup(&blocks, &m, ix, ig, *k), Some(v.clone()));
        }
    }
}
