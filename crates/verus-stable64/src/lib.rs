//! Verified leaf for absolute-target Stable64 growth.
//!
//! `grow_to(target)` grows stable memory to *at least* `target` 64 KiB pages and
//! returns the resulting page count. Stable64 grow is a delta API; the
//! arithmetic lives in verus-ic's `StableMemory::ensure_pages`, and this leaf
//! proves `final_pages >= target_pages` on top of it.
//!
//! One source serves the canister and the verifier: an ordinary build runs this
//! code with the ghost token erased, and `cargo verus verify` proves it.
//!
//! Scope: stable memory must have a single owner, as required by verus-ic. The
//! guard traps if another one is live, and aborts on a refused grow.

use verus_ic::token::StableMemory;
use vstd::prelude::*;

verus! {

#[cfg(verus_keep_ghost)]
use verus_ic::stable64::max_pages;

/// Grow stable memory to at least `target_pages` pages and return the final page count.
#[must_use]
pub fn grow_to(target_pages: u64) -> (final_pages: u64)
    requires
        target_pages as int <= max_pages(),
    ensures
        final_pages >= target_pages,
{
    let mut mem = StableMemory::open();
    mem.ensure_pages(target_pages);
    mem.pages()
}

} // verus!

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::grow_to;

    #[test]
    fn grow_to_absolute_target() {
        verus_ic::bridge::reset_native_memory(0);
        assert_eq!(grow_to(2), 2);
        assert_eq!(verus_ic::bridge::stable64_size(), 2);
        // Already large enough: no grow, report the current size.
        assert_eq!(grow_to(1), 2);
        assert_eq!(verus_ic::bridge::stable64_size(), 2);
        assert_eq!(grow_to(4), 4);
        assert_eq!(verus_ic::bridge::stable64_size(), 4);
        verus_ic::bridge::reset_native_memory(0);
    }
}
