//! Postings stored as runs of consecutive postings, packed by list.
//!
//! A posting key per posting in a stable B-tree costs a node slot each: about 200 bytes of stable
//! memory for a 30-byte key, since nodes are fixed 1 KiB pages left about half full. Here up to
//! 128 consecutive postings share one key of a stable B-tree, a *chunk*: its last posting's key
//! bytes followed by the postings before it walking back. A posting of the same list as the one
//! after it is its member's gap, a member being what follows the list in the key ([`ListKey`]
//! says where a key splits). One of another list is its key, front-coded against the key after
//! it. So a dense list costs a byte or two a posting, and a list of one posting, as an index on a
//! unique property holds every value, costs its key's differing tail rather than a B-tree entry.
//!
//! The chunk lives in the key, not in a value, so the tree reads no value per entry and a lone
//! posting costs what its plain key did. A chunk orders and compares by its last posting alone: the
//! chunk that holds a posting is the first one ending at or after it, one forward step like the
//! plain set's, and chunks are disjoint and ordered, so walking them yields every posting in key
//! order. [`PostingLists`] offers the `BTreeSet` operations its callers use with the same results.
//!
//! Only lone postings, a list's only posting, share a chunk with other lists: a list of two or
//! more keeps chunks of its own, so reading or growing it never walks or rewrites another list's
//! postings. A chunk of lone postings stays short, since finding one walks it.
//!
//! **Boundary.** The crate owns the chunk layout and the set operations. What a posting means, its
//! fields and which of them name its list, belongs to the [`ListKey`] implementation of the crate
//! that stores it.

#![expect(
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::inline_always,
    clippy::struct_excessive_bools,
    reason = "existing violations moved from gleaph-graph-index; remove each lint as the crate becomes clean of it"
)]

mod lists;
mod sweep;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
mod valued;

pub use lists::{ListKey, ListRange, ListRangeBack, Member, PostingLists};
pub use sweep::{OrderedKeySet, Sweep};
pub use valued::Valued;
