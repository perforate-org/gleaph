//! Model-test drivers for a [`ListKey`] implementation: a crate that stores postings under its own
//! keys runs these with a generator of its keys.

use crate::lists::{CHUNK_POSTINGS, Chunk, posting};
use crate::{ListKey, OrderedKeySet, PostingLists};
use ic_stable_structures::{BTreeSet, Storable, VectorMemory};
use std::ops::Bound;

/// A xorshift generator from `seed`, so a failing step replays.
fn xorshift(seed: u64) -> impl FnMut() -> u64 {
    let mut x = seed;
    move || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    }
}

/// Drives the lists and a reference `BTreeSet` through the same operations, `random_key` drawing
/// keys and `doomed` choosing what a sweep removes, then checks every chunk's limits and order.
///
/// # Panics
///
/// When the lists and the model disagree, or a chunk breaks its limits or order.
pub fn lists_answer_like_a_set<K: ListKey + Storable>(
    random_key: fn(&mut dyn FnMut() -> u64) -> K,
    doomed: fn(&K) -> bool,
) {
    let mut lists = PostingLists::<K, _>::init(VectorMemory::default());
    let mut model = BTreeSet::init(VectorMemory::default());
    let mut next = xorshift(0x2545_F491_4F6C_DD1D);
    for step in 0..20_000 {
        let k = random_key(&mut next);
        match next() % 10 {
            0..=5 => assert_eq!(lists.insert(k.clone()), model.insert(k), "insert at {step}"),
            6..=8 => assert_eq!(lists.remove(&k), model.remove(&k), "remove at {step}"),
            _ => assert_eq!(lists.contains(&k), model.contains(&k), "contains at {step}"),
        }
        if step % 700 == 0 {
            // An ascending run of one list, as a build or a growing list appends it.
            let first = random_key(&mut next);
            let mut run: Vec<K> = (0..400)
                .map(|_| random_key(&mut next))
                .filter(|other| other.same_list(&first))
                .collect();
            run.sort();
            for k in run {
                assert_eq!(lists.insert(k.clone()), model.insert(k), "run at {step}");
            }
        }
        if step % 500 == 0 {
            let a = random_key(&mut next);
            let b = random_key(&mut next);
            let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
            let bounds = [
                (Bound::Included(lo.clone()), Bound::Included(hi.clone())),
                (Bound::Excluded(lo.clone()), Bound::Excluded(hi.clone())),
                (Bound::Included(lo.clone()), Bound::Unbounded),
                (Bound::Unbounded, Bound::Excluded(hi.clone())),
                (Bound::Unbounded, Bound::Unbounded),
            ];
            for range in bounds {
                let got: Vec<_> = lists.range(range.clone()).collect();
                let mut back: Vec<_> = lists.range_back(range.clone()).collect();
                back.reverse();
                let want: Vec<_> = model.range(range).collect();
                assert_eq!(got, want, "range at {step}");
                assert_eq!(back, want, "range back at {step}");
            }
            if lo < hi {
                assert_eq!(
                    lists
                        .range_back((Bound::Included(hi), Bound::Included(lo)))
                        .count(),
                    0,
                    "inverted range back at {step}"
                );
            }
        }
        if step % 2_000 == 1_999 {
            // A bounded sweep over a random span.
            let a = random_key(&mut next);
            let b = random_key(&mut next);
            let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
            let budget = (next() % 400) as u32;
            let range = (Bound::Excluded(lo), Bound::Included(hi));
            let want = model.sweep(range.clone(), budget, doomed);
            let got = lists.sweep(range, budget, doomed);
            assert_eq!(got, want, "sweep at {step}");
        }
    }
    assert_eq!(lists.len(), model.len());
    // Chunks stay within the limits and disjoint, each ordered after the last.
    let mut previous: Option<K> = None;
    for chunk in lists.chunks.iter().map(|entry| entry.into_pair().0) {
        let postings: Vec<K> = chunk
            .runs()
            .iter()
            .flat_map(|run| run.members.iter().map(|&m| posting(&run.key, m)))
            .collect();
        assert_eq!(postings.len(), chunk.before_count() + 1);
        assert!(postings.len() <= CHUNK_POSTINGS);
        assert!(postings.len() == 1 || chunk.entry_bytes() <= chunk.byte_cap());
        assert!(postings.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(postings.last(), Some(&chunk.tail()));
        if let Some(previous) = previous {
            assert!(previous < postings[0]);
        }
        previous = Some(chunk.tail());
    }
    lists.clear();
    assert_eq!(lists.range(..).count(), 0);
}

/// Checks that chunks order by their encoded last postings as the keys themselves order, and that
/// a key's encoded list and member agree with [`ListKey::same_list`] and [`ListKey::member`].
///
/// # Panics
///
/// When an encoded order, list or member disagrees with the key's own.
pub fn encoded_order_matches<K: ListKey>(random_key: fn(&mut dyn FnMut() -> u64) -> K) {
    let mut next = xorshift(0x9E37_79B9_7F4A_7C15);
    for _ in 0..20_000 {
        let (a, b) = (random_key(&mut next), random_key(&mut next));
        let (chunk_a, chunk_b) = (Chunk::probe(&a), Chunk::probe(&b));
        assert_eq!(chunk_a.cmp(&chunk_b), a.cmp(&b), "{a:?} vs {b:?}");
        let (bytes_a, bytes_b) = (a.encode(), b.encode());
        assert_eq!(
            bytes_a[..K::list_len(&bytes_a)] == bytes_b[..K::list_len(&bytes_b)],
            a.same_list(&b),
            "{a:?} vs {b:?}"
        );
        assert_eq!(K::member_encoded(&bytes_a), a.member());
        assert_eq!(chunk_a.into_tail(), a);
    }
}
