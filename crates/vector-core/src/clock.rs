//! Per-subject last-writer-wins clock.
//!
//! Every vector mutation carries the Router-allocated `mutation_id` as its stamp, and a stamp
//! names exactly one operation. The clock keeps the highest-stamped operation seen for a subject:
//! a lower stamp is stale, the same stamp is a duplicate, and a higher stamp replaces. Under that
//! premise the clock is a join-semilattice, so the outcome does not depend on delivery order or
//! on duplicate deliveries ([`lemma_fold_order_independent`]).
//!
//! A deleted clock is kept until no operation at or below its stamp can still arrive; dropping it
//! then is unobservable ([`lemma_gc_deleted_unobservable`]). Who guarantees that floor is the
//! cross-canister protocol's business, not this module's.

#![cfg_attr(
    verus_keep_ghost,
    expect(
        missing_docs,
        reason = "Verus synthesizes undocumented `arrow_*` accessors beside `Content`"
    )
)]

use vstd::prelude::*;

verus! {

/// What an operation leaves behind for its subject. `payload` names the embedding bytes; the
/// model only compares names, never bytes.
pub enum Content {
    /// The subject has an embedding.
    Live {
        /// Name of the embedding bytes.
        payload: int,
    },
    /// The subject was deleted and has no row.
    Deleted,
}

/// One operation as the model sees it.
pub struct Op {
    /// The operation's stamp (its `mutation_id`).
    pub stamp: nat,
    /// What the operation leaves for its subject.
    pub content: Content,
}

/// The clock after applying `op`: `None` is a subject never seen (or collected).
pub open spec fn apply(clock: Option<Op>, op: Op) -> Option<Op> {
    match clock {
        None => Some(op),
        Some(cur) => if op.stamp > cur.stamp { Some(op) } else { Some(cur) },
    }
}

/// Applies `ops` left to right.
pub open spec fn fold(clock: Option<Op>, ops: Seq<Op>) -> Option<Op>
    decreases ops.len(),
{
    if ops.len() == 0 {
        clock
    } else {
        fold(apply(clock, ops[0]), ops.drop_first())
    }
}

/// A stamp names exactly one operation, across the clock and every delivery.
pub open spec fn well_formed(clock: Option<Op>, ops: Seq<Op>) -> bool {
    &&& forall|i: int, j: int| #![trigger ops[i], ops[j]]
        0 <= i < ops.len() && 0 <= j < ops.len() && ops[i].stamp == ops[j].stamp
            ==> ops[i] == ops[j]
    &&& forall|i: int| #![trigger ops[i]]
        0 <= i < ops.len() && clock is Some && clock->0.stamp == ops[i].stamp
            ==> clock->0 == ops[i]
}

/// The embedding a reader sees, if any.
pub open spec fn live_payload(clock: Option<Op>) -> Option<int> {
    match clock {
        Some(Op { content: Content::Live { payload }, .. }) => Some(payload),
        _ => None,
    }
}

/// The fold dominates the starting clock and every delivered operation, and is one of them.
proof fn lemma_fold_is_max(clock: Option<Op>, ops: Seq<Op>)
    ensures
        clock is Some ==> fold(clock, ops) is Some && fold(clock, ops)->0.stamp >= clock->0.stamp,
        forall|i: int| #![trigger ops[i]]
            0 <= i < ops.len() ==> fold(clock, ops) is Some && fold(clock, ops)->0.stamp
                >= ops[i].stamp,
        fold(clock, ops) == clock || exists|i: int| #![trigger ops[i]]
            0 <= i < ops.len() && fold(clock, ops) == Some(ops[i]),
    decreases ops.len(),
{
    if ops.len() > 0 {
        let next = apply(clock, ops[0]);
        let rest = ops.drop_first();
        lemma_fold_is_max(next, rest);
        assert forall|i: int| #![trigger ops[i]] 0 <= i < ops.len() implies fold(clock, ops) is Some && fold(
            clock,
            ops,
        )->0.stamp >= ops[i].stamp by {
            if i > 0 {
                assert(rest[i - 1] == ops[i]);
            }
        }
        if fold(next, rest) != next {
            let k = choose|k: int| #![trigger rest[k]] 0 <= k < rest.len() && fold(next, rest) == Some(rest[k]);
            assert(ops[k + 1] == rest[k]);
        } else if next != clock {
            assert(fold(clock, ops) == Some(ops[0]));
        }
    }
}

/// Any two delivery sequences with the same set of operations end in the same clock, so neither
/// reordering nor duplication changes the outcome.
pub proof fn lemma_fold_order_independent(clock: Option<Op>, a: Seq<Op>, b: Seq<Op>)
    requires
        a.to_set() == b.to_set(),
        well_formed(clock, a),
    ensures
        fold(clock, a) == fold(clock, b),
{
    lemma_fold_is_max(clock, a);
    lemma_fold_is_max(clock, b);
    assert forall|i: int| 0 <= i < b.len() implies a.contains(#[trigger] b[i]) by {
        assert(b.to_set().contains(b[i]));
    }
    assert forall|i: int| 0 <= i < a.len() implies b.contains(#[trigger] a[i]) by {
        assert(a.to_set().contains(a[i]));
    }
    let ra = fold(clock, a);
    let rb = fold(clock, b);
    if ra is Some && rb is Some {
        // Each result dominates the other's witness, so the stamps agree.
        if ra != clock {
            let i = choose|i: int| #![trigger a[i]] 0 <= i < a.len() && ra == Some(a[i]);
            let j = choose|j: int| #![trigger b[j]] 0 <= j < b.len() && b[j] == a[i];
            assert(rb->0.stamp >= a[i].stamp);
        }
        if rb != clock {
            let j = choose|j: int| #![trigger b[j]] 0 <= j < b.len() && rb == Some(b[j]);
            let i = choose|i: int| #![trigger a[i]] 0 <= i < a.len() && a[i] == b[j];
            assert(ra->0.stamp >= b[j].stamp);
        }
        assert(ra->0.stamp == rb->0.stamp);
        if ra != clock && rb != clock {
            let i = choose|i: int| #![trigger a[i]] 0 <= i < a.len() && ra == Some(a[i]);
            let j = choose|j: int| #![trigger b[j]] 0 <= j < b.len() && rb == Some(b[j]);
            let k = choose|k: int| #![trigger a[k]] 0 <= k < a.len() && a[k] == b[j];
        } else if ra != clock {
            let i = choose|i: int| #![trigger a[i]] 0 <= i < a.len() && ra == Some(a[i]);
        } else if rb != clock {
            let j = choose|j: int| #![trigger b[j]] 0 <= j < b.len() && rb == Some(b[j]);
            let k = choose|k: int| #![trigger a[k]] 0 <= k < a.len() && a[k] == b[j];
        }
    }
}

/// Collecting a deleted clock is unobservable once every later operation is stamped above it.
pub proof fn lemma_gc_deleted_unobservable(stamp: nat, later: Seq<Op>)
    requires
        forall|i: int| #![trigger later[i]] 0 <= i < later.len() ==> later[i].stamp > stamp,
    ensures
        live_payload(fold(Some(Op { stamp, content: Content::Deleted }), later)) == live_payload(
            fold(None, later),
        ),
    decreases later.len(),
{
    if later.len() > 0 {
        let rest = later.drop_first();
        assert forall|i: int| #![trigger rest[i]] 0 <= i < rest.len() implies rest[i].stamp > stamp by {
            assert(rest[i] == later[i + 1]);
        }
        // Both clocks become `Some(later[0])` after the first delivery.
        assert(apply(Some(Op { stamp, content: Content::Deleted }), later[0]) == Some(later[0]));
        assert(apply(None, later[0]) == Some(later[0]));
    }
}

/// What the canister does with one delivery.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Decision {
    /// The delivery is the new highest stamp: write it.
    Apply,
    /// Stale or duplicate: nothing changes, and the delivery is acknowledged.
    Ignore,
    /// Same stamp, different content: the stamp premise was broken upstream. The clock keeps
    /// what it has; the delivery is acknowledged and recorded, never retried.
    Conflict,
}

/// The executable clock: the highest stamp seen and whether it left a live row.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Clock {
    /// Highest stamp seen for the subject.
    pub stamp: u64,
    /// Whether the operation at that stamp left a live row (false for a delete).
    pub live: bool,
}

/// Decides one delivery against the current clock. `same_content` says whether the delivery
/// carries exactly the operation already recorded at `current.stamp` (same kind, same bytes);
/// the caller only computes it when the stamps match.
#[must_use]
pub fn decide(current: Option<Clock>, stamp: u64, same_content: bool) -> (d: Decision)
    ensures
        d == Decision::Apply <==> (current is None || stamp > current->0.stamp),
        d == Decision::Conflict <==> (current is Some && stamp == current->0.stamp && !same_content),
{
    match current {
        None => Decision::Apply,
        Some(cur) => {
            if stamp > cur.stamp {
                Decision::Apply
            } else if stamp == cur.stamp && !same_content {
                Decision::Conflict
            } else {
                Decision::Ignore
            }
        },
    }
}

} // verus!
