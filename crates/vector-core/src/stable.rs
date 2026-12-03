//! [`Mem`] over the canister's stable memory, through verus-ic's verified guard.
//!
//! [`StableWords`] holds the one live `StableMemory` guard for the duration of a message, so the
//! core is the single owner of stable memory. Its word view is verus-ic's `stable64::words` of the
//! guard's model, and every method is proved against the guard's contracts: nothing here is
//! trusted beyond verus-ic's own bridge cards.

use crate::mem::{Mem, PAGE_WORDS};
use verus_ic::token::StableMemory;
use vstd::prelude::*;

verus! {

#[cfg(verus_keep_ghost)]
use verus_ic::stable64::{max_pages, u32s};

/// Stable memory as words, for one message. Dropping it releases the guard.
pub struct StableWords {
    mem: StableMemory,
}

impl StableWords {
    /// Opens the guard for this message. Traps if a guard is already live.
    #[must_use]
    pub fn open() -> (r: Self) {
        StableWords { mem: StableMemory::open() }
    }
}

impl Mem for StableWords {
    closed spec fn words(&self) -> Seq<u32> {
        u32s(self.mem@)
    }

    fn word_len(&self) -> (r: u64) {
        let pages = self.mem.pages();
        proof {
            assert(pages as int * 65536 / 4 == pages as int * 16384) by (nonlinear_arith);
            assert(pages as int * 16384 <= u64::MAX) by (nonlinear_arith)
                requires
                    pages as int <= max_pages(),
            ;
        }
        pages * PAGE_WORDS
    }

    fn read(&self, w: u64) -> (r: u32) {
        self.mem.read_u32(w)
    }

    fn write(&mut self, w: u64, v: u32) {
        self.mem.write_u32(w, v);
    }

    fn read_words_into(&self, w: u64, dst: &mut [u32]) {
        self.mem.read_u32s_into(w, dst);
    }

    fn write_words(&mut self, w: u64, src: &[u32]) {
        self.mem.write_u32s(w, src);
    }

    fn grow_page(&mut self) -> (ok: bool) {
        let pages = self.mem.pages();
        if u128::from(pages) + 1 > u128::from(u64::MAX / 65536) {
            return false;
        }
        let ghost before = self.mem@;
        self.mem.ensure_pages(pages + 1);
        proof {
            let after = self.mem@;
            assert(u32s(before).len() == pages as int * 16384) by (nonlinear_arith)
                requires
                    before.bytes.len() == pages as int * 65536,
            ;
            assert(u32s(after).len() == pages as int * 16384 + 16384) by (nonlinear_arith)
                requires
                    after.bytes.len() == (pages as int + 1) * 65536,
            ;
        }
        true
    }
}

} // verus!

/// Serializes host tests that share the process-wide native stable-memory backend.
#[cfg(all(test, not(target_arch = "wasm32")))]
static NATIVE_MEMORY: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::StableWords;
    use crate::blocks::{BLOCK_WORDS, Blocks};
    use crate::mem::Mem;

    #[test]
    fn blocks_persist_across_guards_on_stable_memory() {
        let _serial = super::NATIVE_MEMORY
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        verus_ic::bridge::reset_native_memory(0);
        {
            let mut m = StableWords::open();
            let mut blocks = Blocks::format(&mut m).expect("format");
            let a = blocks.alloc(&mut m).expect("a");
            let b = blocks.alloc(&mut m).expect("b");
            blocks.write_owned(&mut m, a, 0, 0xDEAD_BEEF);
            blocks.write_owned(&mut m, b, BLOCK_WORDS - 1, 7);
            blocks.free(&mut m, a);
            assert_eq!(m.word_len(), 3 * BLOCK_WORDS);
        } // the guard is released here, as at the end of a message
        assert_eq!(verus_ic::bridge::stable64_size(), 3);

        let mut m = StableWords::open();
        let mut blocks = Blocks::open(&m);
        assert_eq!(blocks.read_block(&m, 2, BLOCK_WORDS - 1), 7);
        // The freed block comes back before memory grows.
        assert_eq!(blocks.alloc(&mut m), Some(1));
        assert_eq!(blocks.alloc(&mut m), Some(3));
        assert_eq!(verus_ic::bridge::stable64_size(), 4);
        drop(m);
        verus_ic::bridge::reset_native_memory(0);
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod word_slice_tests {
    use super::StableWords;
    use crate::mem::Mem;

    #[test]
    fn word_slices_round_trip_on_stable_memory() {
        let _serial = super::NATIVE_MEMORY
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        verus_ic::bridge::reset_native_memory(0);
        let mut m = StableWords::open();
        assert!(m.grow_page());
        let src: Vec<u32> = (0..300u32).map(|x| x.wrapping_mul(0x0101_0101)).collect();
        m.write_words(1000, &src);
        let mut back = vec![0u32; 300];
        m.read_words_into(1000, &mut back);
        assert_eq!(back, src);
        assert_eq!(m.read(999), 0);
        assert_eq!(m.read(1300), 0);
        drop(m);
        verus_ic::bridge::reset_native_memory(0);
    }
}
