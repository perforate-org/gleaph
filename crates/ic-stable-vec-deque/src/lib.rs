//! **Stable deque** in Internet Computer stable memory: **V1 segmented block-ring** layout with
//! magic **`SVD`** and a 128-byte header. Elements live in fixed-size blocks routed through an
//! on-structure directory: logical index `i` sits at virtual position `(headOff + i) % virtCap`,
//! i.e. block `k = r / blockSlots`, slot `k' = r % blockSlots`, at byte address
//! `dir[k] + k' · SLOT_SIZE`. Drained top-most blocks are recycled through an intrusive free list.
//!
//! The main type is [`VecDeque`], also re-exported as [`StableVecDeque`].
//!
//! # Operations
//!
//! - **O(1)** [`VecDeque::push_front`], [`VecDeque::push_back`], [`VecDeque::pop_front`],
//!   [`VecDeque::pop_back`], [`VecDeque::get`], [`VecDeque::set`] (by logical index): each performs
//!   at most one element encode/decode plus O(64 bytes) of header writes.
//! - Pushing into a full deque additionally appends one block of `blockSlots · SLOT_SIZE` bytes
//!   page-aligned at the end of memory (reused from the free list when one is available), rotates
//!   and at most once doubles the directory (`8 · dirSlots ≤ 8 · (len/blockSlots + 1)` metadata
//!   bytes), and migrates at most one block of boundary slots into the new block. All envelopes
//!   are constants for a fixed element type at a fixed moment in time; growth never relocates
//!   elements in bulk and no operation's cost grows with `len`.
//!
//! # Type parameters
//!
//! - `T`: must be [`ic_stable_structures::Storable`] with a **bounded** layout.
//! - `M`: [`ic_stable_structures::Memory`] (e.g. [`DefaultMemoryImpl`](ic_stable_structures::DefaultMemoryImpl)).
//!
//! All mutation uses `&self` and [`Memory`](ic_stable_structures::Memory); avoid aliasing the same
//! byte range with another mutating wrapper while an iterator is alive.

#![expect(
    clippy::allow_attributes_without_reason,
    clippy::as_conversions,
    clippy::bool_to_int_with_if,
    clippy::cast_possible_truncation,
    clippy::exhaustive_structs,
    clippy::expect_used,
    clippy::if_not_else,
    clippy::indexing_slicing,
    clippy::iter_without_into_iter,
    clippy::struct_excessive_bools,
    clippy::trivially_copy_pass_by_ref,
    missing_docs,
    unreachable_pub,
    unsafe_code,
    reason = "existing violations; remove each lint as the crate becomes clean of it"
)]
#![cfg_attr(
    test,
    expect(
        clippy::large_stack_arrays,
        reason = "existing violations; remove each lint as the crate becomes clean of it"
    )
)]

mod memory;

pub use memory::GrowFailed;
mod slot;
mod storable;
mod types;
#[expect(
    unused_qualifications,
    reason = "the Lean model anchors this file's text (formal/SOURCES.sha256)"
)]
mod vec_deque;

pub use vec_deque::Iter;
pub use vec_deque::{HeaderV1, InitError};
pub use {vec_deque::VecDeque as StableVecDeque, vec_deque::VecDeque};
