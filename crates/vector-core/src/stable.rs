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
use verus_ic::stable64::{max_pages, words};

/// Stable memory as words, for one message. Dropping it releases the guard.
pub struct StableWords {
    mem: StableMemory,
}

impl StableWords {
    /// Opens the guard for this message. Traps if a guard is already live.
    pub fn open() -> (r: Self) {
        StableWords { mem: StableMemory::open() }
    }
}

impl Mem for StableWords {
    closed spec fn words(&self) -> Seq<u32> {
        words(self.mem@)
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
        self.mem.read_word(w)
    }

    fn write(&mut self, w: u64, v: u32) {
        self.mem.write_word(w, v);
    }

    fn grow_page(&mut self) -> (ok: bool) {
        let pages = self.mem.pages();
        if pages as u128 + 1 > (u64::MAX / 65536) as u128 {
            return false;
        }
        let ghost before = self.mem@;
        self.mem.ensure_pages(pages + 1);
        proof {
            let after = self.mem@;
            assert(words(before).len() == pages as int * 16384) by (nonlinear_arith)
                requires
                    before.bytes.len() == pages as int * 65536,
            ;
            assert(words(after).len() == pages as int * 16384 + 16384) by (nonlinear_arith)
                requires
                    after.bytes.len() == (pages as int + 1) * 65536,
            ;
        }
        true
    }
}

} // verus!

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::StableWords;
    use crate::blocks::{BLOCK_WORDS, Blocks};
    use crate::mem::Mem;

    #[test]
    fn blocks_persist_across_guards_on_stable_memory() {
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
